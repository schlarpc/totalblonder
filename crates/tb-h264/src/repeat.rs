//! Repeat pictures: an access unit that shows the stream's last picture again, made to follow
//! any access unit of the stream in decoding order.
//!
//! A repeat is a P picture whose every macroblock is P_Skip (H.264 §7.4.5, §8.4.1.1): with no
//! neighbor that has a motion vector or another reference, the predicted motion vector is zero
//! and the reference is index 0 of list 0, the most recent reference frame in decoding order
//! (§8.2.4.2.1: short-term frames by descending PicNum). So the picture is a copy of that
//! frame. It is itself a reference frame with sliding window marking (§8.2.5.3), so a run of
//! repeats copies the same picture, and `pic_order_cnt_type` 2 (which forbids two
//! non-reference pictures in a row, §7.4.2.1.1) is served too.
//!
//! [`RepeatMaker`] reads the stream's access units as they are sent ([`RepeatMaker::push`]),
//! including the repeats it made, and keeps what the next repeat needs: the active SPS and
//! PPS, PrevRefFrameNum (§7.4.3, `frame_num`), the picture order counts (§8.2.1.1), the field
//! parity of the last picture shown (Table D-1), and the picture timing of the HRD (D.2.3).
//! The slice is written in the stream's own entropy coding: CAVLC (`mb_skip_run` over the
//! whole picture, §7.3.4) or CABAC (`mb_skip_flag` 1 for every macroblock with ctxIdx 11,
//! `end_of_slice_flag` after each macroblock or macroblock pair, §7.3.4, §9.3). The slice QP
//! is 51, where `mb_skip_flag` 1 is the most probable symbol for every `cabac_init_idc`
//! (Table 9-13, ctxIdx 11), so the arithmetic coder only takes MPS paths.
//!
//! Not made (an error says why): a stream with no picture yet, `separate_colour_plane_flag`,
//! slice groups, `pic_order_cnt_type` 1, a last picture with memory management operation 5,
//! an end of sequence, an unpaired field, or an SPS without timing information.

use std::sync::Arc;

use thiserror::Error;

use crate::au::{AccessUnit, Assembler, PictureStructure};
use crate::nal::{Nal, NalType, split_annex_b};
use crate::pps::Pps;
use crate::slice::DecRefPicMarking;
use crate::sps::{PocType, Sps};
use crate::write::{annex_b_access_unit, aud_nal, escape_rbsp, sei_nal};

/// Why no repeat can follow the stream as it stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RepeatError {
    /// No picture with its parameter sets seen yet.
    #[error("no picture with its SPS and PPS seen")]
    Unknown,
    /// The stream ended its sequence (an IDR picture must follow, §7.4.1.2.3).
    #[error("the stream ended its sequence")]
    Ended,
    /// separate_colour_plane_flag 1.
    #[error("separate_colour_plane_flag is not supported")]
    ColourPlanes,
    /// More than one slice group.
    #[error("slice groups are not supported")]
    SliceGroups,
    /// pic_order_cnt_type 1.
    #[error("pic_order_cnt_type 1 is not supported")]
    PocType1,
    /// The last reference picture had memory_management_control_operation 5.
    #[error("memory_management_control_operation 5 before the repeat")]
    Mmco5,
    /// The last picture is the first field of a pair.
    #[error("the last picture is an unpaired field (§7.4.1.2.4)")]
    UnpairedField,
    /// No VUI timing: the frame period is not known.
    #[error("the SPS has no timing information")]
    NoTiming,
    /// The repeat's picture order count cannot be coded from the last reference picture's.
    #[error("the picture order count does not fit pic_order_cnt_lsb")]
    PocRange,
}

/// What the repeat needs of the stream so far.
#[derive(Debug, Clone)]
struct State {
    sps: Arc<Sps>,
    pps: Arc<Pps>,
    aud: bool,
    /// frame_num of the last reference picture.
    prev_ref_frame_num: u32,
    /// PicOrderCntMsb and pic_order_cnt_lsb of the last reference picture (type 0).
    prev_ref_msb: i64,
    prev_ref_lsb: i64,
    /// The greatest order count since the last IDR picture.
    max_poc: i64,
    /// nal_ref_idc of the last reference picture.
    ref_idc: u8,
    mmco5: bool,
    ended: bool,
    unpaired: bool,
    /// The field shown first after the last picture in output order: top (true), bottom, or
    /// none (a progressive picture).
    next_top: Option<bool>,
    /// The order count of the picture that set `next_top`.
    shown_poc: i64,
    /// The fields (frame periods count two) that picture is shown for (D.2.3, Table D-1).
    shown_fields: u32,
    /// cpb_removal_delay of the last access unit in clock ticks from the last buffering period
    /// (0 for the access unit that carries the buffering period).
    cpb: i64,
    /// The end of the output of every picture so far, clock ticks from the last buffering
    /// period (output time plus display duration, D.2.3).
    out_end: i64,
    /// The short-term reference frames: (frame_num, greatest order count).
    refs: Vec<(u32, i64)>,
    /// `refs` follows the decoder (no long-term operation since the last IDR picture).
    refs_known: bool,
}

/// Makes repeats of a stream's last picture (see the module documentation).
#[derive(Debug, Default)]
pub struct RepeatMaker {
    asm: Assembler,
    state: Option<State>,
}

/// The timing of a repeat, for its picture timing SEI when the stream has an HRD. Its
/// output time is when every picture before it has been shown (dpb_output_delay), which is
/// the presentation time of a stream whose PTS follow its HRD.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepeatTiming {
    /// The repeat's DTS less the DTS of the access unit before it, 27 MHz ticks.
    pub dts_step: u64,
    /// Shown for three fields (pic_struct 5 or 6, Table D-1), so the field after it is the
    /// other one than after two: for a stream that goes on at a picture of that parity
    /// (§D.2.3). Only where [`RepeatMaker::three_fields_allowed`].
    pub three: bool,
}

impl RepeatMaker {
    /// Nothing seen.
    pub fn new() -> Self {
        Self::default()
    }

    /// The next access unit of the stream in decoding order, in the byte stream format
    /// (a repeat that was sent too).
    pub fn push(&mut self, data: &[u8]) {
        let (nals, _) = split_annex_b(data);
        let mut aus: Vec<AccessUnit> = Vec::new();
        for n in nals {
            if let Ok(nal) = Nal::new(n.to_vec()) {
                aus.extend(self.asm.push(nal));
            }
        }
        aus.extend(self.asm.finish());
        for au in aus {
            self.note(&au);
        }
    }

    fn note(&mut self, au: &AccessUnit) {
        let (Some(p), Some(sps), Some(pps)) = (&au.picture, &au.sps, &au.pps) else {
            if au.end_of_sequence
                && let Some(s) = self.state.as_mut()
            {
                s.ended = true;
            }
            return;
        };
        let top = p.poc.top.unwrap_or(i64::MIN);
        let bottom = p.poc.bottom.unwrap_or(i64::MIN);
        let poc_max = top.max(bottom);
        let prev = self.state.take();
        let fresh = p.idr || p.mmco5 || prev.is_none();
        let mut s = prev.unwrap_or(State {
            sps: sps.clone(),
            pps: pps.clone(),
            aud: false,
            prev_ref_frame_num: 0,
            prev_ref_msb: 0,
            prev_ref_lsb: 0,
            max_poc: poc_max,
            ref_idc: 1,
            mmco5: false,
            ended: false,
            unpaired: false,
            next_top: None,
            shown_poc: i64::MIN,
            shown_fields: 2,
            cpb: 0,
            out_end: 0,
            refs: Vec::new(),
            refs_known: false,
        });
        s.sps = sps.clone();
        s.pps = pps.clone();
        s.aud = au.aud.is_some();
        s.ended = au.end_of_sequence;
        if fresh {
            s.max_poc = poc_max;
            s.shown_poc = i64::MIN;
        } else {
            s.max_poc = s.max_poc.max(poc_max);
        }
        if p.nal_ref_idc != 0 {
            s.prev_ref_frame_num = p.frame_num;
            s.ref_idc = p.nal_ref_idc;
            s.mmco5 = p.mmco5;
            let lsb = i64::from(p.first_slice.pic_order_cnt_lsb);
            let own = if p.structure == PictureStructure::BottomField {
                bottom
            } else {
                top
            };
            s.prev_ref_lsb = lsb;
            s.prev_ref_msb = own.saturating_sub(lsb);
            // The short-term reference frames (§8.2.5): what an IDR picture leaves, sliding
            // window or memory management operation 1 removes; the long-term operations are
            // not followed (the repeat then copies index 0 as it comes).
            if p.idr || p.mmco5 {
                s.refs.clear();
                s.refs_known = true;
            }
            let max = sps.max_frame_num().max(1);
            let wrap = |f: u32| -> i64 {
                if f > p.frame_num {
                    i64::from(f) - i64::from(max)
                } else {
                    i64::from(f)
                }
            };
            match &p.first_slice.dec_ref_pic_marking {
                Some(DecRefPicMarking::Adaptive(ops)) => {
                    for o in ops {
                        if o.op == 1 && !p.structure.is_field() {
                            let x = i64::from(p.frame_num) - (i64::from(o.args[0]) + 1);
                            s.refs.retain(|(f, _)| wrap(*f) != x);
                        } else if o.op != 5 {
                            s.refs_known = false;
                        }
                    }
                }
                Some(DecRefPicMarking::SlidingWindow) if !p.second_field => {
                    let keep = sps.max_num_ref_frames.max(1) as usize;
                    while s.refs.len() >= keep {
                        let oldest = s
                            .refs
                            .iter()
                            .enumerate()
                            .min_by_key(|(_, (f, _))| wrap(*f))
                            .map(|(k, _)| k);
                        match oldest {
                            Some(k) => {
                                s.refs.remove(k);
                            }
                            None => break,
                        }
                    }
                }
                _ => {}
            }
            match s.refs.iter_mut().find(|(f, _)| *f == p.frame_num) {
                Some(r) => r.1 = r.1.max(poc_max),
                None => s.refs.push((p.frame_num, poc_max)),
            }
        }
        s.unpaired = p.structure.is_field() && !p.second_field;
        // the parity after the picture shown last (the greatest order count)
        if poc_max >= s.shown_poc && !p.second_field {
            s.shown_poc = poc_max;
            s.shown_fields = au.duration_fields();
            let ps = au.sei.pic_timing.and_then(|t| t.pic_struct);
            s.next_top = if sps.frame_mbs_only {
                None
            } else {
                match (ps, p.structure) {
                    (Some(3), _) => Some(true),
                    (Some(4), _) => Some(false),
                    (Some(5), _) => Some(false),
                    (Some(6), _) => Some(true),
                    (Some(0 | 7 | 8), _) => None,
                    // a field pair: the next frame begins with the field this one began with
                    (_, PictureStructure::TopField) => Some(true),
                    (_, PictureStructure::BottomField) => Some(false),
                    _ => Some(p.poc.top.unwrap_or(0) <= p.poc.bottom.unwrap_or(0)),
                }
            };
        }
        if let Some((c, d)) = au.sei.pic_timing.and_then(|t| t.delays) {
            // Removal and output times in clock ticks from the last buffering period (C.1.2,
            // C.2.2): an access unit with a buffering period is the new origin, and its
            // cpb_removal_delay counts from the one before.
            let c = i64::from(c);
            if au.sei.buffering_period.is_some() {
                s.out_end -= c;
                s.cpb = 0;
            } else {
                s.cpb = c;
            }
            let end = s.cpb + i64::from(d) + i64::from(au.duration_fields());
            s.out_end = if fresh { end } else { s.out_end.max(end) };
        }
        self.state = Some(s);
    }

    /// The fields the picture shown last is shown for (2 or 3; frame doubling and tripling
    /// count 4 and 6): its presentation time plus that many fields is where the next picture
    /// shown begins.
    pub fn last_shown_fields(&self) -> Option<u32> {
        self.state.as_ref().map(|s| s.shown_fields)
    }

    /// Whether the first field after the picture shown last is the top field (`None`: a
    /// progressive stream, or nothing seen).
    pub fn next_top(&self) -> Option<bool> {
        self.state.as_ref().and_then(|s| s.next_top)
    }

    /// Whether a repeat may be shown for three fields ([`RepeatTiming::three`]): a stream
    /// coded with fields (frame_mbs_only_flag 0) that sends pic_struct, the field order known.
    pub fn three_fields_allowed(&self) -> bool {
        self.state.as_ref().is_some_and(|s| {
            !s.sps.frame_mbs_only && s.sps.pic_struct_present() && s.next_top.is_some()
        })
    }

    /// The frame period of the stream, as (seconds numerator, denominator): two ticks of the
    /// VUI's `num_units_in_tick / time_scale` (E.2.1).
    pub fn frame_period(&self) -> Option<(u64, u64)> {
        let s = self.state.as_ref()?;
        let (n, t) = s.sps.timing()?;
        (n > 0 && t > 0).then_some((2 * u64::from(n), u64::from(t)))
    }

    /// Whether a repeat can follow the stream now.
    pub fn check(&self) -> Result<(), RepeatError> {
        let s = self.state.as_ref().ok_or(RepeatError::Unknown)?;
        if s.ended {
            return Err(RepeatError::Ended);
        }
        syntax_allows(&s.sps, &s.pps)?;
        if s.mmco5 {
            return Err(RepeatError::Mmco5);
        }
        if s.unpaired {
            return Err(RepeatError::UnpairedField);
        }
        Ok(())
    }

    /// The repeat that follows the stream now, as one access unit in the byte stream format:
    /// an access unit delimiter if the stream has them, a picture timing SEI if the SPS asks
    /// for one, and one slice of P_Skip macroblocks. The caller gives it back to
    /// [`RepeatMaker::push`] when it sends it.
    pub fn repeat(&self, timing: RepeatTiming) -> Result<Vec<u8>, RepeatError> {
        self.check()?;
        let three = timing.three && self.three_fields_allowed();
        let s = self.state.as_ref().ok_or(RepeatError::Unknown)?;
        let sps = &s.sps;
        let pps = &s.pps;
        let frame_num = (s.prev_ref_frame_num + 1) % sps.max_frame_num().max(1);
        let interlaced = !sps.frame_mbs_only;
        let top_first = s.next_top.unwrap_or(true);
        // Order counts above every picture so far: the repeat is shown after all of them.
        let base = s.max_poc.saturating_add(2);
        let (top_poc, delta_bottom) = if interlaced && !top_first {
            (base + 1, -1)
        } else if interlaced {
            (base, 1)
        } else {
            (base, 0)
        };
        let mut nals: Vec<Vec<u8>> = Vec::new();
        if s.aud {
            // primary_pic_type 1: I and P slices (Table 7-5)
            nals.push(aud_nal(1).map(|a| a.to_vec()).unwrap_or_default());
        }
        let pic_struct = if !sps.pic_struct_present() {
            None
        } else if interlaced && s.next_top.is_some() {
            Some(match (top_first, three) {
                (true, false) => 3u8,
                (false, false) => 4,
                (true, true) => 5,
                (false, true) => 6,
            })
        } else {
            Some(0)
        };
        let delays = sps.timing_hrd().map(|h| {
            let tick = sps.timing().map_or(1, |(n, t)| {
                (u128::from(n) * 27_000_000).div_ceil(u128::from(t).max(1))
            });
            let steps = |x: u64| ((u128::from(x) + tick / 2) / tick.max(1)) as u64;
            let cpb = s.cpb + steps(timing.dts_step) as i64;
            // output when every picture before has been shown
            let dpb = (s.out_end - cpb).max(0);
            let mask = |len: u8| (1i64 << len.min(32)) - 1;
            (
                (cpb & mask(h.cpb_removal_delay_length)) as u32,
                h.cpb_removal_delay_length,
                (dpb & mask(h.dpb_output_delay_length)) as u32,
                h.dpb_output_delay_length,
            )
        });
        if delays.is_some() || pic_struct.is_some() {
            let mut b = BitOut::default();
            if let Some((c, cl, d, dl)) = delays {
                b.put(c, cl);
                b.put(d, dl);
            }
            if let Some(ps) = pic_struct {
                b.put(u32::from(ps), 4);
                for _ in 0..crate::sei::num_clock_ts(ps) {
                    b.put(0, 1); // clock_timestamp_flag
                }
            }
            // the payload ends byte aligned (D.1.1: bit_equal_to_one, then zero bits)
            if !b.aligned() {
                b.put(1, 1);
                b.align_zero();
            }
            nals.push(sei_nal(&[(crate::sei::PIC_TIMING, &b.bytes)]));
        }
        // The slice header (§7.3.3).
        let mut b = BitOut::default();
        b.ue(0); // first_mb_in_slice
        b.ue(5); // slice_type: P, every slice of the picture
        b.ue(u32::from(pps.id));
        b.put(frame_num, sps.log2_max_frame_num);
        if interlaced {
            b.put(0, 1); // field_pic_flag: a frame
        }
        if let PocType::Type0 { log2_max_poc_lsb } = sps.poc {
            let max_lsb = 1i64 << log2_max_poc_lsb;
            let lsb = top_poc.rem_euclid(max_lsb);
            // the PicOrderCntMsb a decoder derives from the last reference picture (8-3)
            let (pm, pl) = (s.prev_ref_msb, s.prev_ref_lsb);
            let msb = if lsb < pl && pl - lsb >= max_lsb / 2 {
                pm + max_lsb
            } else if lsb > pl && lsb - pl > max_lsb / 2 {
                pm - max_lsb
            } else {
                pm
            };
            if msb + lsb != top_poc {
                return Err(RepeatError::PocRange);
            }
            b.put(lsb as u32, log2_max_poc_lsb);
            if pps.bottom_field_pic_order_in_frame_present {
                b.se(delta_bottom);
            }
        }
        if pps.redundant_pic_cnt_present {
            b.ue(0);
        }
        // num_ref_idx_active_override_flag 1, num_ref_idx_l0_active_minus1 0: one reference,
        // the one the skipped macroblocks copy (the stream may hold fewer than its PPS says)
        b.put(1, 1);
        b.ue(0);
        // ref_pic_list_modification (§7.3.3.1, §8.2.4.3.1): index 0 is the reference frame
        // shown last (the greatest order count), which with B pictures used for reference
        // need not be the one decoded last (the highest PicNum, index 0 of the initial list)
        let max = i64::from(sps.max_frame_num().max(1));
        let curr = i64::from(frame_num);
        let pic_num = |f: u32| {
            let f = i64::from(f);
            if f > curr { f - max } else { f }
        };
        let shown = s
            .refs
            .iter()
            .max_by_key(|(_, poc)| *poc)
            .map(|(f, _)| pic_num(*f));
        let newest = s.refs.iter().map(|(f, _)| pic_num(*f)).max();
        match shown {
            Some(t) if s.refs_known && Some(t) != newest && t < curr => {
                b.put(1, 1); // ref_pic_list_modification_flag_l0
                b.ue(0); // modification_of_pic_nums_idc 0: subtract from picNumPred
                b.ue((curr - t - 1) as u32); // abs_diff_pic_num_minus1
                b.ue(3); // end of the loop
            }
            _ => b.put(0, 1),
        }
        if pps.weighted_pred {
            // pred_weight_table (§7.3.3.2): default weights for the one reference
            b.ue(0); // luma_log2_weight_denom
            let chroma = sps.chroma_array_type() != 0;
            if chroma {
                b.ue(0); // chroma_log2_weight_denom
            }
            b.put(0, 1); // luma_weight_l0_flag
            if chroma {
                b.put(0, 1); // chroma_weight_l0_flag
            }
        }
        b.put(0, 1); // dec_ref_pic_marking: adaptive_ref_pic_marking_mode_flag 0
        // SliceQPY 51 (7-30)
        let qp_delta = 51 - 26 - pps.pic_init_qp_minus26;
        let mbs = sps.pic_width_in_mbs * sps.frame_height_in_mbs();
        let mbaff = sps.mb_adaptive_frame_field && interlaced;
        if pps.entropy_coding_mode {
            b.ue(CABAC_INIT_IDC);
        }
        b.se(qp_delta);
        if pps.deblocking_filter_control_present {
            b.ue(1); // disable_deblocking_filter_idc: off (nothing to filter, §8.7.2.1)
        }
        if pps.entropy_coding_mode {
            // cabac_alignment_one_bit
            while !b.aligned() {
                b.put(1, 1);
            }
            let mut e = Cabac::new(&mut b, CABAC_INIT_IDC, 51);
            for mb in 0..mbs {
                e.skip();
                // end_of_slice_flag after each macroblock, or each pair in an MBAFF frame
                if !mbaff || mb % 2 == 1 {
                    e.terminate(mb + 1 == mbs);
                }
            }
            b.align_zero();
        } else {
            b.ue(mbs); // mb_skip_run
            b.put(1, 1); // rbsp_stop_one_bit
            b.align_zero();
        }
        let mut slice = vec![(s.ref_idc.max(1) << 5) | 1];
        escape_rbsp(&b.bytes, &mut slice);
        nals.push(slice);
        let mut out = Vec::new();
        annex_b_access_unit(nals.iter().map(Vec::as_slice), &mut out);
        Ok(out)
    }
}

/// Whether a stream with these parameter sets can be continued with repeats after any of its
/// pictures ([`RepeatMaker::check`]), but one with memory management operation 5 (the
/// picture's own, `tb_h264::au::Picture::mmco5`), the end of a sequence or an unpaired field:
/// one colour plane, one slice group, `pic_order_cnt_type` 0 or 2, and VUI timing that gives
/// the frame period. A multiplexer that keeps a video PID from running dry with repeats
/// cannot do so for a stream that fails it, so a passthrough gate refuses such a stream.
pub fn syntax_allows(sps: &Sps, pps: &Pps) -> Result<(), RepeatError> {
    if sps.separate_colour_plane {
        return Err(RepeatError::ColourPlanes);
    }
    if pps.num_slice_groups > 1 {
        return Err(RepeatError::SliceGroups);
    }
    if matches!(sps.poc, PocType::Type1 { .. }) {
        return Err(RepeatError::PocType1);
    }
    if !sps.timing().is_some_and(|(n, t)| n > 0 && t > 0) {
        return Err(RepeatError::NoTiming);
    }
    Ok(())
}

/// Whether the first field an access unit shows is the top field: its pic_struct (Table D-1:
/// 1, 3 and 5 begin with the top field, 2, 4 and 6 with the bottom one), else a field
/// picture's parity or the order of a frame's field order counts (§8.2.1). The access unit
/// is read on its own, so it must carry its SPS and PPS (a random access point does, SCTE
/// 128-2 §6.4.1). `None` for a progressive picture, or when it cannot be told.
pub fn first_field_top(data: &[u8]) -> Option<bool> {
    let mut asm = Assembler::new();
    let mut aus: Vec<AccessUnit> = Vec::new();
    for n in split_annex_b(data).0 {
        if let Ok(nal) = Nal::new(n.to_vec()) {
            aus.extend(asm.push(nal));
        }
    }
    aus.extend(asm.finish());
    let au = aus.into_iter().find(|a| a.picture.is_some())?;
    let p = au.picture.as_ref()?;
    match au.sei.pic_timing.and_then(|t| t.pic_struct) {
        Some(1 | 3 | 5) => Some(true),
        Some(2 | 4 | 6) => Some(false),
        Some(_) => None,
        None if p.structure.is_field() => Some(p.structure == PictureStructure::TopField),
        None => match (p.poc.top, p.poc.bottom) {
            (Some(t), Some(b)) if t != b => Some(t < b),
            _ => None,
        },
    }
}

/// Whether an access unit in the byte stream format holds an IDR picture (nal_unit_type 5).
pub fn has_idr(data: &[u8]) -> bool {
    split_annex_b(data)
        .0
        .iter()
        .any(|n| n.first().is_some_and(|b| b & 0x1F == NalType::IDR.0))
}

/// The cabac_init_idc of repeats: 2 gives ctxIdx 11 the highest probability state at QP 51.
const CABAC_INIT_IDC: u32 = 2;

/// (m, n) of ctxIdx 11 (mb_skip_flag of P slices) for cabac_init_idc 0, 1, 2 (Table 9-13).
const SKIP_CTX_INIT: [(i32, i32); 3] = [(23, 33), (22, 25), (29, 16)];

/// rangeTabLPS (Table 9-44), by pStateIdx and qCodIRangeIdx.
const RANGE_LPS: [[u16; 4]; 64] = [
    [128, 176, 208, 240],
    [128, 167, 197, 227],
    [128, 158, 187, 216],
    [123, 150, 178, 205],
    [116, 142, 169, 195],
    [111, 135, 160, 185],
    [105, 128, 152, 175],
    [100, 122, 144, 166],
    [95, 116, 137, 158],
    [90, 110, 130, 150],
    [85, 104, 123, 142],
    [81, 99, 117, 135],
    [77, 94, 111, 128],
    [73, 89, 105, 122],
    [69, 85, 100, 116],
    [66, 80, 95, 110],
    [62, 76, 90, 104],
    [59, 72, 86, 99],
    [56, 69, 81, 94],
    [53, 65, 77, 89],
    [51, 62, 73, 85],
    [48, 59, 69, 80],
    [46, 56, 66, 76],
    [43, 53, 63, 72],
    [41, 50, 59, 69],
    [39, 48, 56, 65],
    [37, 45, 54, 62],
    [35, 43, 51, 59],
    [33, 41, 48, 56],
    [32, 39, 46, 53],
    [30, 37, 43, 50],
    [29, 35, 41, 48],
    [27, 33, 39, 45],
    [26, 31, 37, 43],
    [24, 30, 35, 41],
    [23, 28, 33, 39],
    [22, 27, 32, 37],
    [21, 26, 30, 35],
    [20, 24, 29, 33],
    [19, 23, 27, 31],
    [18, 22, 26, 30],
    [17, 21, 25, 28],
    [16, 20, 23, 27],
    [15, 19, 22, 25],
    [14, 18, 21, 24],
    [14, 17, 20, 23],
    [13, 16, 19, 22],
    [12, 15, 18, 21],
    [12, 14, 17, 20],
    [11, 14, 16, 19],
    [11, 13, 15, 18],
    [10, 12, 15, 17],
    [10, 12, 14, 16],
    [9, 11, 13, 15],
    [9, 11, 12, 14],
    [8, 10, 12, 14],
    [8, 9, 11, 13],
    [7, 9, 11, 12],
    [7, 9, 10, 12],
    [7, 8, 10, 11],
    [6, 8, 9, 11],
    [6, 7, 9, 10],
    [6, 7, 8, 9],
    [2, 2, 2, 2],
];

/// The arithmetic encoder of §9.3.4.2 for the two kinds of bin a repeat has: `mb_skip_flag`
/// 1 in ctxIdx 11, which is its most probable symbol (the module documentation), and
/// `end_of_slice_flag` (ctxIdx 276, coded with the terminate process).
struct Cabac<'a> {
    out: &'a mut BitOut,
    low: u32,
    range: u32,
    first: bool,
    outstanding: u32,
    p_state: usize,
}

impl<'a> Cabac<'a> {
    fn new(out: &'a mut BitOut, idc: u32, qp: i32) -> Self {
        let (m, n) = SKIP_CTX_INIT[idc as usize % 3];
        // 9.3.1.1, (9-5)
        let pre = (((m * qp.clamp(0, 51)) >> 4) + n).clamp(1, 126);
        // pre > 63: valMPS 1 (the construction picks QP and cabac_init_idc so it is)
        let p_state = (pre - 64).clamp(0, 62) as usize;
        Cabac {
            out,
            low: 0,
            range: 510,
            first: true,
            outstanding: 0,
            p_state,
        }
    }

    fn put_bit(&mut self, b: u32) {
        if self.first {
            self.first = false;
        } else {
            self.out.put(b, 1);
        }
        while self.outstanding > 0 {
            self.out.put(1 - b, 1);
            self.outstanding -= 1;
        }
    }

    fn renorm(&mut self) {
        while self.range < 256 {
            if self.low < 256 {
                self.put_bit(0);
            } else if self.low >= 512 {
                self.low -= 512;
                self.put_bit(1);
            } else {
                self.low -= 256;
                self.outstanding += 1;
            }
            self.range <<= 1;
            self.low <<= 1;
        }
    }

    /// mb_skip_flag 1, the most probable symbol: EncodeDecision's MPS path (9.3.4.2).
    fn skip(&mut self) {
        let q = ((self.range >> 6) & 3) as usize;
        self.range -= u32::from(RANGE_LPS[self.p_state][q]);
        self.p_state = (self.p_state + 1).min(62);
        self.renorm();
    }

    /// end_of_slice_flag: EncodeTerminate (9.3.4.5), and EncodeFlush after a 1, whose last
    /// bit is the rbsp_stop_one_bit.
    fn terminate(&mut self, last: bool) {
        self.range -= 2;
        if last {
            self.low += self.range;
            self.range = 2;
            self.renorm();
            self.put_bit((self.low >> 9) & 1);
            self.out.put(((self.low >> 7) & 3) | 1, 2);
        } else {
            self.renorm();
        }
    }
}

/// A bit writer, most significant bit first.
#[derive(Debug, Default)]
struct BitOut {
    bytes: Vec<u8>,
    bits: u8,
}

impl BitOut {
    fn put(&mut self, v: u32, n: u8) {
        for k in (0..n.min(32)).rev() {
            if self.bits == 0 {
                self.bytes.push(0);
            }
            if (v >> k) & 1 == 1
                && let Some(last) = self.bytes.last_mut()
            {
                *last |= 0x80 >> self.bits;
            }
            self.bits = (self.bits + 1) % 8;
        }
    }

    fn aligned(&self) -> bool {
        self.bits == 0
    }

    fn align_zero(&mut self) {
        self.bits = 0;
    }

    /// ue(v) (§9.1).
    fn ue(&mut self, v: u32) {
        let x = u64::from(v) + 1;
        let len = 64 - x.leading_zeros() as u8;
        self.put(0, len - 1);
        for k in (0..len).rev() {
            self.put(((x >> k) & 1) as u32, 1);
        }
    }

    /// se(v) (§9.1.1).
    fn se(&mut self, v: i32) {
        let k = if v > 0 {
            2 * v.unsigned_abs() - 1
        } else {
            2 * v.unsigned_abs()
        };
        self.ue(k);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests")]
mod tests {
    use super::*;

    #[test]
    fn exp_golomb() {
        let mut b = BitOut::default();
        b.ue(0);
        b.ue(1);
        b.ue(2);
        b.ue(3);
        b.se(-1);
        b.align_zero();
        // 1 010 011 00100 011 -> 1010 0110 0100 011(0)
        assert_eq!(b.bytes, vec![0b1010_0110, 0b0100_0110]);
    }

    #[test]
    fn mps_state_at_qp51() {
        let mut o = BitOut::default();
        let c = Cabac::new(&mut o, CABAC_INIT_IDC, 51);
        // (29 * 51 >> 4) + 16 = 108: pStateIdx 44, valMPS 1
        assert_eq!(c.p_state, 44);
        for (m, n) in SKIP_CTX_INIT {
            assert!(((m * 51) >> 4) + n > 63);
        }
    }
}
