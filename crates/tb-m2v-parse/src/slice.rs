//! The slice, macroblock and block layers: the syntax of H.262 6.2.4 to 6.2.6 with the
//! decoding process of 7.2 (variable length decoding, DC prediction) and 7.6.3 (motion
//! vectors and their predictors), and the predictors of skipped macroblocks (7.6.6).
//!
//! [`parse_slice`] reads one slice and tells a [`Visitor`] what it read, in stream order:
//! the slice extension, each macroblock's modes, motion vectors, coefficients and its end,
//! runs of skipped macroblocks, and every [`Problem`] of the syntax with its position. It
//! reconstructs no samples and judges nothing beyond the syntax; the verifier's rules and the
//! decoder's reconstruction are visitors.
//!
//! When the data cannot be decoded further the parse stops ([`Aborted`]) after reporting the
//! problem; a problem found when the slice's data ran out (or only zero bits were left) is
//! reported as [`Problem::Truncated`] at the end of the data instead.

use crate::bits::BitReader;
use crate::tables;
use crate::vlc::{DctSym, Tables};
use crate::{FRAME, I, P};

/// What the slice layer needs to know about the picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SliceParams {
    /// picture_coding_type: [`crate::I`], [`crate::P`] or [`crate::B`].
    pub ptype: u8,
    /// picture_structure: top field 1, bottom field 2, frame 3.
    pub structure: u8,
    /// f_code\[s\]\[t\].
    pub f_code: [[u8; 2]; 2],
    /// intra_dc_precision (0 to 3: 8 to 11 bits).
    pub dc_prec: u8,
    /// frame_pred_frame_dct.
    pub fpfd: bool,
    /// concealment_motion_vectors.
    pub cmv: bool,
    /// q_scale_type.
    pub q_scale_type: bool,
    /// intra_vlc_format.
    pub intra_vlc: bool,
    /// chroma_format: 1 = 4:2:0, 2 = 4:2:2, 3 = 4:4:4.
    pub chroma: u8,
    /// Macroblocks per row.
    pub mb_w: u32,
    /// Macroblock rows of this picture (half the frame's for a field picture).
    pub mb_h: u32,
    /// vertical_size greater than 2800 (slice_vertical_position_extension present).
    pub vsize_gt_2800: bool,
}

/// The motion type of a macroblock (frame_motion_type or field_motion_type, Tables 6-17 and
/// 6-18), or the implied one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MotionType {
    /// Frame-based prediction in a frame picture.
    Frame,
    /// Field-based prediction in a frame picture (two vectors).
    FieldInFrame,
    /// Field-based prediction in a field picture.
    Field,
    /// 16x8 motion compensation in a field picture.
    Mc16x8,
    /// Dual-prime.
    DualPrime,
}

/// Where something was found: a bit position in the slice's payload (the bytes after the
/// slice start code) or the slice itself, and the macroblock being decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct At {
    /// Bit position in the payload; `None` for the slice as a whole (its start code).
    pub bit: Option<usize>,
    /// macroblock_address of the macroblock being decoded, if one is.
    pub mb: Option<u32>,
}

/// A violation of the syntax (or of a semantic rule the syntax alone decides) found while
/// parsing. Those marked "stops" end the parse of the slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    /// The data end inside a macroblock, or only zero bits are left where a code is needed.
    /// Stops.
    Truncated,
    /// slice_vertical_position addresses a row beyond the picture. Stops.
    SliceVpos {
        /// slice_vertical_position.
        vertical_position: u32,
        /// The row it addresses, from 1.
        row: u32,
        /// Macroblock rows of the picture.
        mb_h: u32,
    },
    /// quantiser_scale_code of the slice is 0.
    SliceQscaleZero,
    /// extra_information_slice bytes are present.
    SliceExtraInfo {
        /// Their number.
        bytes: u32,
    },
    /// The slice contains no macroblock. Stops.
    SliceEmpty,
    /// macroblock_escape without end. Stops.
    EndlessEscape,
    /// macroblock_stuffing of ISO/IEC 11172-2.
    MbStuffing,
    /// No macroblock_address_increment code starts with these 11 bits. Stops.
    MbAddrVlc {
        /// The next 11 bits.
        peek: u32,
    },
    /// The macroblock address is beyond the end of the slice's row. Stops.
    SliceRowOverrun {
        /// The address the increment gives.
        address: i64,
        /// The row, from 0.
        row: u32,
        /// The last address of the row.
        row_end: u32,
    },
    /// No macroblock_type code of this picture type starts with these 6 bits. Stops.
    MbTypeVlc {
        /// The next 6 bits.
        peek: u32,
    },
    /// frame_motion_type (`frame` true) or field_motion_type '00', reserved. Stops.
    MbMotionType {
        /// A frame picture.
        frame: bool,
    },
    /// quantiser_scale_code of a macroblock is 0.
    MbQscaleZero,
    /// Dual-prime outside a forward-only macroblock of a P-picture.
    MbDualPrime,
    /// No motion_code starts with these 11 bits. Stops.
    MvCodeVlc {
        /// The next 11 bits.
        peek: u32,
    },
    /// A motion vector is coded with an f_code outside 1 to 9. Stops.
    MvFcodeUnusable {
        /// s.
        s: usize,
        /// t.
        t: usize,
        /// The f_code.
        f_code: u8,
    },
    /// A motion vector delta is outside the range of its f_code.
    MvDeltaRange {
        /// The delta.
        delta: i32,
        /// The range.
        low: i32,
        /// The range.
        high: i32,
        /// The f_code.
        f_code: u8,
    },
    /// A vertical field vector in a frame picture doubles to a predictor out of range.
    MvFieldHalfRange {
        /// The vector.
        v: i32,
        /// The predictor it makes.
        p: i32,
        /// The range.
        low: i32,
        /// The range.
        high: i32,
        /// The f_code.
        f_code: u8,
    },
    /// The marker bit after a concealment motion vector is '0'.
    MbConcealMarker,
    /// No coded_block_pattern code starts with these 9 bits. Stops.
    MbCbpVlc {
        /// The next 9 bits.
        peek: u32,
    },
    /// coded_block_pattern 0 with 4:2:0.
    MbCbpZero,
    /// No dct_dc_size code. Stops.
    BlkDcSizeVlc,
    /// No DCT coefficient code starts with these 16 bits. Stops.
    BlkCoefVlc {
        /// The block, 0 to 11.
        block: u32,
        /// The coefficient index reached.
        n: u32,
        /// The next 16 bits.
        peek: u32,
    },
    /// Escape with signed_level 0 (forbidden).
    BlkEscZero {
        /// The block.
        block: u32,
    },
    /// Escape with signed_level -2048 (reserved).
    BlkEscReserved {
        /// The block.
        block: u32,
    },
    /// Escape for a (run, level) that has a code of its own.
    BlkEscRedundant {
        /// The block.
        block: u32,
        /// The run.
        run: u32,
        /// The level.
        level: i32,
    },
    /// A run carries the coefficient index past 63. Stops.
    BlkOverrun {
        /// The block.
        block: u32,
        /// The run.
        run: u32,
        /// The index reached.
        n: u32,
    },
    /// intra_slice is '1' but the slice has non-intra macroblocks.
    SliceIntraFlag,
    /// Non-zero bits after the 23 zero bits that end the slice.
    StuffNonZero,
}

/// The slice extension (intra_slice_flag '1'), or its absence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SliceExtension {
    /// intra_slice.
    pub intra_slice: bool,
    /// slice_picture_id_enable.
    pub picture_id_enable: bool,
    /// slice_picture_id.
    pub picture_id: u8,
}

/// A run of skipped macroblocks (7.6.6), with the state their prediction needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Skipped {
    /// The first skipped address.
    pub from: u32,
    /// One past the last (the address of the macroblock that follows them).
    pub to: u32,
    /// The previous macroblock was intra.
    pub prev_intra: bool,
    /// The previous macroblock's (macroblock_motion_forward, macroblock_motion_backward).
    pub prev_dirs: (bool, bool),
    /// The motion vector predictors PMV\[r\]\[s\]\[t\] before the run (B-pictures take the
    /// vectors from PMV\[0\]\[s\]; in P-pictures they are reset to zero after the run).
    pub pmv: [[[i32; 2]; 2]; 2],
}

/// A macroblock as decoded, at its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Macroblock {
    /// macroblock_address.
    pub addr: u32,
    /// Column (macroblock units).
    pub col: u32,
    /// Row of this picture (macroblock units).
    pub row: u32,
    /// macroblock_quant.
    pub quant: bool,
    /// macroblock_motion_forward.
    pub motion_forward: bool,
    /// macroblock_motion_backward.
    pub motion_backward: bool,
    /// macroblock_pattern.
    pub pattern_flag: bool,
    /// macroblock_intra.
    pub intra: bool,
    /// The motion type (as implied when not coded).
    pub mode: MotionType,
    /// dct_type '1': field DCT.
    pub field_dct: bool,
    /// quantiser_scale (the value, Table 7-6) in force for the blocks.
    pub quantiser_scale: i32,
    /// vector\[r\]\[s\]\[t\] in half samples (concealment vectors in vector\[0\]\[0\]).
    pub vectors: [[[i32; 2]; 2]; 2],
    /// motion_vertical_field_select\[r\]\[s\].
    pub field_select: [[bool; 2]; 2],
    /// dmvector\[t\] of dual-prime.
    pub dmv: [i32; 2],
    /// The coded blocks, block 0 in the most significant of `block_count` bits (as
    /// pattern_code\[i\] of 6.3.17.4: block i coded if bit `block_count - 1 - i` is set).
    pub pattern: u32,
    /// Blocks in the macroblock: 6, 8 or 12.
    pub block_count: u32,
}

/// What the caller does with what the parser reads. Every method has an empty default; a
/// visitor implements what it needs. They are called in stream order, with the position
/// ([`At`]) where the verifier reports a finding.
#[allow(unused_variables)]
pub trait Visitor {
    /// A problem of the syntax.
    fn problem(&mut self, p: Problem, at: At) {}
    /// The slice extension, right after slice_picture_id (`Some`), or at the point where it
    /// would be (`None`).
    fn slice_extension(&mut self, ext: Option<SliceExtension>, at: At) {}
    /// The slice has macroblocks; `row` is the macroblock row it addresses (from 0).
    fn slice_begin(&mut self, row: u32) {}
    /// One macroblock_escape was read.
    fn mb_escape(&mut self) {}
    /// The first macroblock of the slice is at `addr`.
    fn first_macroblock(&mut self, addr: u32, row: u32, col: u32, at: At) {}
    /// Macroblocks were skipped.
    fn skipped(&mut self, s: &Skipped, at_bit: usize) {}
    /// macroblock_modes() of the current macroblock was read: `field_dct` (dct_type '1'),
    /// `quant` (a quantiser_scale_code was read) and `dual_prime`.
    fn modes(&mut self, field_dct: bool, quant: bool, dual_prime: bool) {}
    /// One component of a motion vector: vector\[r\]\[s\]\[t\] = `v`.
    fn vector(&mut self, r: usize, s: usize, t: usize, v: i32, at: At) {}
    /// A concealment motion vector was read (before its marker bit).
    fn conceal(&mut self) {}
    /// The motion of a non-intra macroblock, after the predictors were updated.
    fn motion(&mut self, mb: &Macroblock, at: At) {}
    /// coded_block_pattern() was read.
    fn coded_pattern(&mut self) {}
    /// The blocks of the macroblock begin.
    fn blocks_begin(&mut self, intra: bool) {}
    /// Block `i` begins.
    fn block_begin(&mut self, i: u32) {}
    /// The DC coefficient of intra block `i`, component `cc` (0 luma, 1 Cb, 2 Cr):
    /// QFS\[0\] = `value` (the predictor plus `diff`, from a dct_dc_size of `size`).
    fn intra_dc(&mut self, i: u32, cc: usize, value: i32, diff: i32, size: u32, at: At) {}
    /// An escape was read.
    fn escape(&mut self) {}
    /// A coefficient of block `i`: QFS\[`n`\] = `level` (scan order), with the
    /// quantiser_scale in force.
    fn coefficient(&mut self, i: u32, n: u32, level: i32, intra: bool, qscale: i32, at: At) {}
    /// Block `i` ended (end_of_block) with `coefs` coefficients after the DC.
    fn block_end(&mut self, i: u32, coefs: u64) {}
    /// The macroblock ended; `start_bit` is where it began.
    fn macroblock_end(&mut self, mb: &Macroblock, start_bit: usize, at: At) {}
}

/// The parse of a slice stopped early; the problem was reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Aborted;

struct Dec<'a, 'b, V: Visitor> {
    t: &'a Tables,
    pp: &'a SliceParams,
    v: &'a mut V,
    br: BitReader<'b>,
    mb: Option<u32>,
    // predictors and state of 7.2.1 and 7.6.3
    dc_pred: [i32; 3],
    pmv: [[[i32; 2]; 2]; 2],
    qscale: i32,
}

/// Parses one slice. `payload` is the bytes after the slice start code up to the next start
/// code; `vertical_position` is the start code's value (slice_vertical_position).
pub fn parse_slice<V: Visitor>(
    t: &Tables,
    pp: &SliceParams,
    v: &mut V,
    vertical_position: u32,
    payload: &[u8],
) -> Result<(), Aborted> {
    let mut d = Dec {
        t,
        pp,
        v,
        br: BitReader::new(payload),
        mb: None,
        dc_pred: [0; 3],
        pmv: [[[0; 2]; 2]; 2],
        qscale: 2,
    };
    d.slice(vertical_position)
}

impl<V: Visitor> Dec<'_, '_, V> {
    #[inline]
    fn at(&self) -> At {
        At {
            bit: Some(self.br.pos()),
            mb: self.mb,
        }
    }

    #[inline]
    fn slice_at(&self) -> At {
        At {
            bit: None,
            mb: self.mb,
        }
    }

    #[inline]
    fn problem(&mut self, p: Problem) {
        let at = self.at();
        self.v.problem(p, at);
    }

    fn abort(&mut self, p: Problem) -> Aborted {
        if self.br.overrun() || self.br.rest_is_zero() {
            let at = At {
                bit: Some(self.br.len()),
                mb: self.mb,
            };
            self.v.problem(Problem::Truncated, at);
        } else {
            self.problem(p);
        }
        Aborted
    }

    fn reset_dc(&mut self) {
        self.dc_pred = [1 << (7 + i32::from(self.pp.dc_prec)); 3];
    }

    fn slice(&mut self, vertical_position: u32) -> Result<(), Aborted> {
        let pp = self.pp;
        let mut row = vertical_position.wrapping_sub(1);
        if pp.vsize_gt_2800 {
            let ext = self.br.read(3);
            row += ext << 7;
        }
        if row >= pp.mb_h {
            let at = At {
                bit: None,
                mb: None,
            };
            self.v.problem(
                Problem::SliceVpos {
                    vertical_position,
                    row: row + 1,
                    mb_h: pp.mb_h,
                },
                at,
            );
            return Err(Aborted);
        }
        let q = self.br.read(5);
        if q == 0 {
            self.problem(Problem::SliceQscaleZero);
        }
        self.set_qscale(q.max(1));
        let mut intra_slice = false;
        if self.br.peek(1) == 1 {
            self.br.skip(1);
            intra_slice = self.br.bit();
            let enable = self.br.bit();
            let id = self.br.read(6) as u8;
            let at = self.at();
            self.v.slice_extension(
                Some(SliceExtension {
                    intra_slice,
                    picture_id_enable: enable,
                    picture_id: id,
                }),
                at,
            );
            let mut n = 0u32;
            while self.br.peek(1) == 1 && !self.br.overrun() {
                self.br.skip(9);
                n += 1;
            }
            if n > 0 {
                self.problem(Problem::SliceExtraInfo { bytes: n });
            }
        } else {
            let at = self.at();
            self.v.slice_extension(None, at);
        }
        self.br.skip(1); // extra_bit_slice '0'
        if self.br.overrun() || self.br.peek(23) == 0 {
            let at = self.slice_at();
            self.v.problem(Problem::SliceEmpty, at);
            return Err(Aborted);
        }

        self.reset_dc();
        self.pmv = [[[0; 2]; 2]; 2];
        let row_base = row * pp.mb_w;
        let row_end = row_base + pp.mb_w - 1;
        self.v.slice_begin(row);
        let mut prev_addr: i64 = i64::from(row_base) - 1;
        let mut first = true;
        let mut prev_intra = false;
        let mut prev_dirs = (false, false);
        let mut non_intra_in_slice = false;
        let block_count: u32 = match pp.chroma {
            1 => 6,
            2 => 8,
            _ => 12,
        };

        loop {
            let mb_start = self.br.pos();
            let mut inc = 0u32;
            loop {
                let w = self.br.peek(11);
                if w == tables::MB_ESCAPE.bits {
                    self.br.skip(11);
                    inc += 33;
                    self.v.mb_escape();
                    if inc > 33 * 400 {
                        return Err(self.abort(Problem::EndlessEscape));
                    }
                } else if w == 0b000_0000_1111 {
                    self.problem(Problem::MbStuffing);
                    self.br.skip(11);
                } else {
                    break;
                }
            }
            let Some((idx, len)) = self
                .t
                .mb_addr_inc
                .get(self.br.peek(self.t.mb_addr_inc.bits()))
            else {
                let w = self.br.peek(11);
                return Err(self.abort(Problem::MbAddrVlc { peek: w }));
            };
            self.br.skip(len);
            inc += u32::from(tables::MB_ADDR_INC.get(idx).map_or(1, |c| c.1));
            let addr64 = prev_addr + i64::from(inc);
            if addr64 > i64::from(row_end) {
                self.mb = Some(addr64.min(i64::from(u32::MAX)) as u32);
                return Err(self.abort(Problem::SliceRowOverrun {
                    address: addr64,
                    row,
                    row_end,
                }));
            }
            let addr = addr64 as u32;
            self.mb = Some(addr);
            let col = addr - row_base;
            if first {
                let at = self.at();
                self.v.first_macroblock(addr, row, col, at);
            } else if inc > 1 {
                self.reset_dc();
                let s = Skipped {
                    from: prev_addr as u32 + 1,
                    to: addr,
                    prev_intra,
                    prev_dirs,
                    pmv: self.pmv,
                };
                let bit = self.br.pos();
                self.v.skipped(&s, bit);
                if pp.ptype == P {
                    self.pmv = [[[0; 2]; 2]; 2];
                }
                self.mb = Some(addr);
            }

            // ---- macroblock_modes()
            let ty_lut = self
                .t
                .mb_type
                .get(usize::from(pp.ptype) - 1)
                .ok_or(Aborted)?;
            let Some((ti, tlen)) = ty_lut.get(self.br.peek(ty_lut.bits())) else {
                let w = self.br.peek(6);
                return Err(self.abort(Problem::MbTypeVlc { peek: w }));
            };
            self.br.skip(tlen);
            let table = match pp.ptype {
                I => tables::MB_TYPE_I,
                P => tables::MB_TYPE_P,
                _ => tables::MB_TYPE_B,
            };
            let ty = table.get(ti).copied().ok_or(Aborted)?;
            let frame_pic = pp.structure == FRAME;
            let mut mode = if frame_pic {
                MotionType::Frame
            } else {
                MotionType::Field
            };
            if ty.motion_forward || ty.motion_backward {
                if frame_pic {
                    if !pp.fpfd {
                        mode = match self.br.read(2) {
                            1 => MotionType::FieldInFrame,
                            2 => MotionType::Frame,
                            3 => MotionType::DualPrime,
                            _ => {
                                return Err(self.abort(Problem::MbMotionType { frame: true }));
                            }
                        };
                    }
                } else {
                    mode = match self.br.read(2) {
                        1 => MotionType::Field,
                        2 => MotionType::Mc16x8,
                        3 => MotionType::DualPrime,
                        _ => {
                            return Err(self.abort(Problem::MbMotionType { frame: false }));
                        }
                    };
                }
            }
            let field_dct = frame_pic && !pp.fpfd && (ty.intra || ty.pattern) && self.br.bit();
            if ty.quant {
                let q = self.br.read(5);
                if q == 0 {
                    self.problem(Problem::MbQscaleZero);
                } else {
                    self.set_qscale(q);
                }
            }
            let dual = mode == MotionType::DualPrime;
            if dual && (pp.ptype != P || ty.motion_backward) {
                self.problem(Problem::MbDualPrime);
            }
            self.v.modes(field_dct, ty.quant, dual);

            // ---- motion vectors
            let mut vec = [[[0i32; 2]; 2]; 2];
            let mut fsel = [[false; 2]; 2];
            let mut dmv = [0i32; 2];
            let conceal = ty.intra && pp.cmv;
            if ty.motion_forward || conceal {
                self.motion_vectors(0, mode, &mut vec, &mut fsel, &mut dmv)?;
            }
            if ty.motion_backward {
                self.motion_vectors(1, mode, &mut vec, &mut fsel, &mut dmv)?;
            }
            if conceal {
                self.v.conceal();
                if !self.br.bit() {
                    self.problem(Problem::MbConcealMarker);
                }
            }
            // predictor updates of Tables 7-9 and 7-10, resets of 7.6.3.4
            if ty.intra {
                if pp.cmv {
                    self.pmv[1][0] = self.pmv[0][0];
                } else {
                    self.pmv = [[[0; 2]; 2]; 2];
                }
            } else {
                match mode {
                    MotionType::Frame | MotionType::Field => {
                        if ty.motion_forward {
                            self.pmv[1][0] = self.pmv[0][0];
                        }
                        if ty.motion_backward {
                            self.pmv[1][1] = self.pmv[0][1];
                        }
                    }
                    MotionType::DualPrime => self.pmv[1][0] = self.pmv[0][0],
                    MotionType::FieldInFrame | MotionType::Mc16x8 => {}
                }
                if pp.ptype == P && !ty.motion_forward {
                    self.pmv = [[[0; 2]; 2]; 2];
                }
            }
            let mut m = Macroblock {
                addr,
                col,
                row,
                quant: ty.quant,
                motion_forward: ty.motion_forward,
                motion_backward: ty.motion_backward,
                pattern_flag: ty.pattern,
                intra: ty.intra,
                mode,
                field_dct,
                quantiser_scale: self.qscale,
                vectors: vec,
                field_select: fsel,
                dmv,
                pattern: 0,
                block_count,
            };
            if !ty.intra {
                let at = self.at();
                self.v.motion(&m, at);
            }

            // ---- coded_block_pattern()
            let mut pattern: u32 = if ty.intra { (1 << block_count) - 1 } else { 0 };
            if ty.pattern {
                let Some((ci, clen)) = self.t.cbp.get(self.br.peek(self.t.cbp.bits())) else {
                    let w = self.br.peek(9);
                    return Err(self.abort(Problem::MbCbpVlc { peek: w }));
                };
                self.br.skip(clen);
                let cbp = u32::from(tables::CBP.get(ci).map_or(0, |c| c.1));
                match pp.chroma {
                    1 => {
                        if cbp == 0 {
                            self.problem(Problem::MbCbpZero);
                        }
                        pattern = cbp;
                    }
                    2 => pattern = (cbp << 2) | self.br.read(2),
                    _ => pattern = (cbp << 6) | self.br.read(6),
                }
                self.v.coded_pattern();
            }
            m.pattern = pattern;

            // ---- block()
            if !ty.intra {
                self.reset_dc();
                non_intra_in_slice = true;
            }
            self.v.blocks_begin(ty.intra);
            for i in 0..block_count {
                if pattern & (1 << (block_count - 1 - i)) != 0 {
                    self.block(i, ty.intra)?;
                }
            }
            if self.br.overrun() {
                return Err(self.abort(Problem::Truncated));
            }

            let at = self.at();
            self.v.macroblock_end(&m, mb_start, at);
            prev_intra = ty.intra;
            prev_dirs = (ty.motion_forward, ty.motion_backward);
            prev_addr = i64::from(addr);
            first = false;
            if self.br.peek(23) == 0 {
                break;
            }
        }
        if intra_slice && non_intra_in_slice {
            self.mb = None;
            let at = self.slice_at();
            self.v.problem(Problem::SliceIntraFlag, at);
        }
        if !self.br.rest_is_zero() {
            self.problem(Problem::StuffNonZero);
        }
        Ok(())
    }

    fn set_qscale(&mut self, code: u32) {
        let table = if self.pp.q_scale_type {
            &tables::QUANTIZER_SCALE_NON_LINEAR
        } else {
            &tables::QUANTIZER_SCALE_LINEAR
        };
        self.qscale = i32::from(table.get(code as usize).copied().unwrap_or(2));
    }

    /// motion_vectors(s) of 6.2.5.2 with the decoding of 7.6.3.1.
    fn motion_vectors(
        &mut self,
        s: usize,
        mode: MotionType,
        vec: &mut [[[i32; 2]; 2]; 2],
        fsel: &mut [[bool; 2]; 2],
        dmv: &mut [i32; 2],
    ) -> Result<(), Aborted> {
        let count = if matches!(mode, MotionType::FieldInFrame | MotionType::Mc16x8) {
            2
        } else {
            1
        };
        let field_format = mode != MotionType::Frame;
        let dual = mode == MotionType::DualPrime;
        for r in 0..count {
            if count == 2 || (field_format && !dual) {
                fsel[r][s] = self.br.bit();
            }
            for t in 0..2usize {
                let Some((mi, mlen)) = self
                    .t
                    .motion_code
                    .get(self.br.peek(self.t.motion_code.bits()))
                else {
                    let w = self.br.peek(11);
                    return Err(self.abort(Problem::MvCodeVlc { peek: w }));
                };
                self.br.skip(mlen);
                let code = i32::from(tables::MOTION_CODE.get(mi).map_or(0, |c| c.1));
                let f_code = self.pp.f_code[s][t];
                if !(1..=9).contains(&f_code) {
                    return Err(self.abort(Problem::MvFcodeUnusable { s, t, f_code }));
                }
                let r_size = u32::from(f_code) - 1;
                let f = 1i32 << r_size;
                let high = 16 * f - 1;
                let low = -16 * f;
                let range = 32 * f;
                let delta = if f == 1 || code == 0 {
                    code
                } else {
                    let residual = self.br.read(r_size) as i32;
                    let d = (code.abs() - 1) * f + residual + 1;
                    if code < 0 { -d } else { d }
                };
                if dual {
                    dmv[t] = if self.br.bit() {
                        if self.br.bit() { -1 } else { 1 }
                    } else {
                        0
                    };
                }
                if delta < low || delta > high {
                    self.problem(Problem::MvDeltaRange {
                        delta,
                        low,
                        high,
                        f_code,
                    });
                }
                let halve = field_format && t == 1 && self.pp.structure == FRAME;
                let prediction = if halve {
                    self.pmv[r][s][t] >> 1
                } else {
                    self.pmv[r][s][t]
                };
                let mut v = prediction + delta;
                if v < low {
                    v += range;
                }
                if v > high {
                    v -= range;
                }
                if halve {
                    let p = v * 2;
                    if p < low || p > high {
                        self.problem(Problem::MvFieldHalfRange {
                            v,
                            p,
                            low,
                            high,
                            f_code,
                        });
                    }
                    self.pmv[r][s][t] = p;
                } else {
                    self.pmv[r][s][t] = v;
                }
                vec[r][s][t] = v;
                let at = self.at();
                self.v.vector(r, s, t, v, at);
            }
        }
        Ok(())
    }

    /// block(i) of 6.2.6 with the variable length decoding of 7.2.
    fn block(&mut self, i: u32, intra: bool) -> Result<(), Aborted> {
        let pp = self.pp;
        let cc = if i < 4 { 0usize } else { 1 + (i as usize & 1) };
        let lut = &self.t.dct[usize::from(intra && pp.intra_vlc)];
        let qscale = self.qscale;
        let mut n: u32;
        self.v.block_begin(i);
        let mut coefs = 0u64;
        if intra {
            let size_lut = if cc == 0 {
                &self.t.dc_size_luma
            } else {
                &self.t.dc_size_chroma
            };
            let Some((si, slen)) = size_lut.get(self.br.peek(size_lut.bits())) else {
                return Err(self.abort(Problem::BlkDcSizeVlc));
            };
            self.br.skip(slen);
            let table = if cc == 0 {
                tables::DC_SIZE_LUMA
            } else {
                tables::DC_SIZE_CHROMA
            };
            let size = u32::from(table.get(si).map_or(0, |c| c.1));
            let diff = if size == 0 {
                0
            } else {
                let v = self.br.read(size) as i32;
                let half = 1i32 << (size - 1);
                if v >= half { v } else { v + 1 - 2 * half }
            };
            let qfs0 = self.dc_pred[cc] + diff;
            let at = self.at();
            self.v.intra_dc(i, cc, qfs0, diff, size, at);
            self.dc_pred[cc] = qfs0;
            n = 1;
        } else {
            n = 0;
        }
        let mut first = !intra;
        loop {
            let run: u32;
            let level: i32;
            if first && self.br.peek(1) == 1 {
                // Table B.14 note 3: '1 s' is run 0, level 1 for the first coefficient
                let s = self.br.read(2) & 1;
                run = 0;
                level = if s == 1 { -1 } else { 1 };
            } else {
                let (sym, len) = lut.get(self.br.peek(16));
                match sym {
                    DctSym::Invalid => {
                        let w = self.br.peek(16);
                        return Err(self.abort(Problem::BlkCoefVlc {
                            block: i,
                            n,
                            peek: w,
                        }));
                    }
                    DctSym::Eob => {
                        self.br.skip(len);
                        break;
                    }
                    DctSym::Escape => {
                        self.br.skip(len);
                        run = self.br.read(6);
                        let raw = self.br.read(12);
                        level = if raw & 0x800 != 0 {
                            raw as i32 - 4096
                        } else {
                            raw as i32
                        };
                        self.v.escape();
                        if raw == 0 {
                            self.problem(Problem::BlkEscZero { block: i });
                        } else if raw == 0x800 {
                            self.problem(Problem::BlkEscReserved { block: i });
                        } else if lut.has_code(run, level.unsigned_abs()) {
                            self.problem(Problem::BlkEscRedundant {
                                block: i,
                                run,
                                level,
                            });
                        }
                    }
                    DctSym::Coef(r, l) => {
                        self.br.skip(len);
                        run = u32::from(r);
                        level = if self.br.bit() {
                            -i32::from(l)
                        } else {
                            i32::from(l)
                        };
                    }
                }
            }
            first = false;
            n += run;
            if n > 63 {
                return Err(self.abort(Problem::BlkOverrun { block: i, run, n }));
            }
            let at = self.at();
            self.v.coefficient(i, n, level, intra, qscale, at);
            coefs += 1;
            n += 1;
        }
        self.v.block_end(i, coefs);
        Ok(())
    }
}
