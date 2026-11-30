//! Picture order count (H.264 §8.2.1): TopFieldOrderCnt and BottomFieldOrderCnt of every
//! picture, for the three pic_order_cnt_type values.
//!
//! The arithmetic is done in 64 bits and saturates; a result outside the 32-bit range that
//! §8.2.1 allows is reported by [`Poc::in_range`] rather than wrapped.

use crate::slice::SliceHeader;
use crate::sps::{PocType, Sps};

/// The picture order counts of one picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Poc {
    /// TopFieldOrderCnt (frames and top fields).
    pub top: Option<i64>,
    /// BottomFieldOrderCnt (frames and bottom fields).
    pub bottom: Option<i64>,
}

impl Poc {
    /// PicOrderCnt() (8-1): the smaller of the two for a frame, the field's own otherwise.
    pub fn pic_order_cnt(&self) -> i64 {
        match (self.top, self.bottom) {
            (Some(t), Some(b)) => t.min(b),
            (Some(t), None) => t,
            (None, Some(b)) => b,
            (None, None) => 0,
        }
    }

    /// True if every value is within −2^31 to 2^31 − 1 (§8.2.1).
    pub fn in_range(&self) -> bool {
        let ok = |v: Option<i64>| v.is_none_or(|v| i32::try_from(v).is_ok());
        ok(self.top) && ok(self.bottom)
    }
}

/// What the next picture needs from the pictures before it (§8.2.1.1 to §8.2.1.3).
#[derive(Debug, Clone, Default)]
pub(crate) struct PocState {
    /// Type 0: PicOrderCntMsb and pic_order_cnt_lsb of the previous reference picture.
    prev_msb: i64,
    prev_lsb: i64,
    /// Types 1 and 2: FrameNumOffset and frame_num of the previous picture.
    prev_frame_num_offset: i64,
    prev_frame_num: i64,
}

/// Facts of the current picture that the POC process needs.
pub(crate) struct PicInfo<'a> {
    pub(crate) idr: bool,
    pub(crate) nal_ref_idc: u8,
    pub(crate) mmco5: bool,
    pub(crate) slice: &'a SliceHeader,
}

impl PocState {
    /// Derives the picture order counts of the current picture and updates the state for the
    /// next one.
    pub(crate) fn decode(&mut self, sps: &Sps, pic: &PicInfo<'_>) -> Poc {
        let s = pic.slice;
        let frame_num = i64::from(s.frame_num);
        let max_frame_num = i64::from(sps.max_frame_num());
        let field = s.field_pic;
        let bottom = s.bottom_field;
        let mut poc = match &sps.poc {
            PocType::Type0 { log2_max_poc_lsb } => {
                let max_lsb = 1i64 << log2_max_poc_lsb;
                let (prev_msb, prev_lsb) = if pic.idr {
                    (0, 0)
                } else {
                    (self.prev_msb, self.prev_lsb)
                };
                let lsb = i64::from(s.pic_order_cnt_lsb);
                let msb = if lsb < prev_lsb && prev_lsb - lsb >= max_lsb / 2 {
                    prev_msb.saturating_add(max_lsb)
                } else if lsb > prev_lsb && lsb - prev_lsb > max_lsb / 2 {
                    prev_msb.saturating_sub(max_lsb)
                } else {
                    prev_msb
                };
                let p = if !field {
                    let top = msb.saturating_add(lsb);
                    Poc {
                        top: Some(top),
                        bottom: Some(top.saturating_add(i64::from(s.delta_pic_order_cnt_bottom))),
                    }
                } else if !bottom {
                    Poc {
                        top: Some(msb.saturating_add(lsb)),
                        bottom: None,
                    }
                } else {
                    Poc {
                        top: None,
                        bottom: Some(msb.saturating_add(lsb)),
                    }
                };
                if pic.nal_ref_idc != 0 {
                    if pic.mmco5 {
                        // §8.2.1.1: after an mmco 5 the next picture uses (0, top after the
                        // reset) unless this was a bottom field, then (0, 0).
                        let temp = p.pic_order_cnt();
                        self.prev_msb = 0;
                        self.prev_lsb = if field && bottom {
                            0
                        } else {
                            p.top.map_or(0, |t| t.saturating_sub(temp))
                        };
                    } else {
                        self.prev_msb = msb;
                        self.prev_lsb = lsb;
                    }
                }
                p
            }
            PocType::Type1 {
                offset_for_non_ref_pic,
                offset_for_top_to_bottom_field,
                offset_for_ref_frame,
                ..
            } => {
                let offset = self.frame_num_offset(pic.idr, frame_num, max_frame_num);
                let n = offset_for_ref_frame.len() as i64;
                let mut abs = if n != 0 {
                    offset.saturating_add(frame_num)
                } else {
                    0
                };
                if pic.nal_ref_idc == 0 && abs > 0 {
                    abs -= 1;
                }
                let mut expected = 0i64;
                if abs > 0 {
                    let cycle_cnt = (abs - 1) / n;
                    let in_cycle = (abs - 1) % n;
                    let delta_per_cycle: i64 =
                        offset_for_ref_frame.iter().map(|&v| i64::from(v)).sum();
                    expected = cycle_cnt.saturating_mul(delta_per_cycle);
                    for v in offset_for_ref_frame.iter().take(in_cycle as usize + 1) {
                        expected = expected.saturating_add(i64::from(*v));
                    }
                }
                if pic.nal_ref_idc == 0 {
                    expected = expected.saturating_add(i64::from(*offset_for_non_ref_pic));
                }
                let d0 = i64::from(s.delta_pic_order_cnt[0]);
                let d1 = i64::from(s.delta_pic_order_cnt[1]);
                let t2b = i64::from(*offset_for_top_to_bottom_field);
                let p = if !field {
                    let top = expected.saturating_add(d0);
                    Poc {
                        top: Some(top),
                        bottom: Some(top.saturating_add(t2b).saturating_add(d1)),
                    }
                } else if !bottom {
                    Poc {
                        top: Some(expected.saturating_add(d0)),
                        bottom: None,
                    }
                } else {
                    Poc {
                        top: None,
                        bottom: Some(expected.saturating_add(t2b).saturating_add(d0)),
                    }
                };
                self.after_type_1_2(offset, frame_num, pic.mmco5);
                p
            }
            PocType::Type2 => {
                let offset = self.frame_num_offset(pic.idr, frame_num, max_frame_num);
                let temp = if pic.idr {
                    0
                } else if pic.nal_ref_idc == 0 {
                    offset
                        .saturating_add(frame_num)
                        .saturating_mul(2)
                        .saturating_sub(1)
                } else {
                    offset.saturating_add(frame_num).saturating_mul(2)
                };
                let p = if !field {
                    Poc {
                        top: Some(temp),
                        bottom: Some(temp),
                    }
                } else if !bottom {
                    Poc {
                        top: Some(temp),
                        bottom: None,
                    }
                } else {
                    Poc {
                        top: None,
                        bottom: Some(temp),
                    }
                };
                self.after_type_1_2(offset, frame_num, pic.mmco5);
                p
            }
        };
        if pic.mmco5 {
            // §8.2.1: after decoding, a picture with memory_management_control_operation 5
            // has its counts made relative to tempPicOrderCnt = PicOrderCnt(CurrPic). It
            // starts a new order (every earlier picture is output before it, C.4.4), so the
            // value reported is the one after this step.
            let temp = poc.pic_order_cnt();
            poc.top = poc.top.map(|t| t.saturating_sub(temp));
            poc.bottom = poc.bottom.map(|b| b.saturating_sub(temp));
        }
        poc
    }

    fn frame_num_offset(&self, idr: bool, frame_num: i64, max_frame_num: i64) -> i64 {
        if idr {
            0
        } else if self.prev_frame_num > frame_num {
            self.prev_frame_num_offset.saturating_add(max_frame_num)
        } else {
            self.prev_frame_num_offset
        }
    }

    fn after_type_1_2(&mut self, offset: i64, frame_num: i64, mmco5: bool) {
        if mmco5 {
            self.prev_frame_num_offset = 0;
            self.prev_frame_num = 0;
        } else {
            self.prev_frame_num_offset = offset;
            self.prev_frame_num = frame_num;
        }
    }
}
