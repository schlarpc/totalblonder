//! AVC (H.264) elementary stream at the level of NAL units and access units: enough to check
//! the carriage rules of H.222.0 §2.14 and SCTE 128-1/128-2 and to set up the buffer model.
//!
//! The stream is in byte stream format (H.264 Annex B; H.222.0 §2.14.1). A NAL unit starts
//! after a start code prefix 0x000001; its first byte gives nal_unit_type (H.264 Table 7-1).
//! An access unit begins with an access unit delimiter (type 9) when the stream has them, and
//! here also at every PES packet start, so that a missing delimiter is seen.

use std::collections::VecDeque;

use crate::bits::{Bits, rbsp};

/// NAL unit types used here (H.264 Table 7-1).
pub(crate) const NAL_SLICE: u8 = 1;
pub(crate) const NAL_IDR: u8 = 5;
pub(crate) const NAL_SEI: u8 = 6;
pub(crate) const NAL_SPS: u8 = 7;
pub(crate) const NAL_PPS: u8 = 8;
pub(crate) const NAL_AUD: u8 = 9;

/// Bytes kept of an SPS for parsing (up to the VUI timing fields with room to spare).
const SPS_CAPTURE: usize = 256;
/// Bytes kept of a slice for first_mb_in_slice and slice_type.
const SLICE_CAPTURE: usize = 12;
/// NAL units remembered per access unit.
const MAX_NALS: usize = 256;

/// The fields of a sequence parameter set the checks use (H.264 §7.3.2.1.1, Annex E.1.1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Sps {
    pub(crate) profile_idc: u8,
    /// constraint_set0..5 flags and the two reserved bits, as in the SPS.
    pub(crate) constraints: u8,
    pub(crate) level_idc: u8,
    pub(crate) chroma_format_idc: u32,
    pub(crate) gaps_allowed: bool,
    pub(crate) frame_mbs_only: bool,
    pub(crate) vui: bool,
    /// timing_info_present_flag of the VUI, with num_units_in_tick and time_scale.
    pub(crate) timing: Option<(u32, u32)>,
    pub(crate) fixed_frame_rate: bool,
}

/// Parses an SPS from the bytes after its NAL header (`None` if it is cut short before the
/// fields needed; then nothing is concluded).
pub(crate) fn parse_sps(ebsp: &[u8]) -> Option<Sps> {
    let d = rbsp(ebsp);
    let mut b = Bits::new(&d);
    let mut s = Sps {
        profile_idc: b.u(8)? as u8,
        constraints: b.u(8)? as u8,
        level_idc: b.u(8)? as u8,
        chroma_format_idc: 1,
        ..Sps::default()
    };
    b.ue()?; // seq_parameter_set_id
    if matches!(
        s.profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        s.chroma_format_idc = b.ue()?;
        if s.chroma_format_idc == 3 {
            b.bit()?; // separate_colour_plane_flag
        }
        b.ue()?; // bit_depth_luma_minus8
        b.ue()?; // bit_depth_chroma_minus8
        b.bit()?; // qpprime_y_zero_transform_bypass_flag
        if b.bit()? {
            // seq_scaling_matrix_present_flag: scaling_list() (§7.3.2.1.1.1)
            let n = if s.chroma_format_idc == 3 { 12 } else { 8 };
            for i in 0..n {
                if b.bit()? {
                    let size = if i < 6 { 16 } else { 64 };
                    let (mut last, mut next) = (8i32, 8i32);
                    for _ in 0..size {
                        if next != 0 {
                            next = (last + b.se()? + 256) % 256;
                        }
                        if next != 0 {
                            last = next;
                        }
                    }
                }
            }
        }
    }
    b.ue()?; // log2_max_frame_num_minus4
    match b.ue()? {
        0 => {
            b.ue()?; // log2_max_pic_order_cnt_lsb_minus4
        }
        1 => {
            b.bit()?;
            b.se()?;
            b.se()?;
            for _ in 0..b.ue()?.min(255) {
                b.se()?;
            }
        }
        _ => {}
    }
    b.ue()?; // max_num_ref_frames
    s.gaps_allowed = b.bit()?;
    b.ue()?; // pic_width_in_mbs_minus1
    b.ue()?; // pic_height_in_map_units_minus1
    s.frame_mbs_only = b.bit()?;
    if !s.frame_mbs_only {
        b.bit()?; // mb_adaptive_frame_field_flag
    }
    b.bit()?; // direct_8x8_inference_flag
    if b.bit()? {
        for _ in 0..4 {
            b.ue()?; // frame_crop_*_offset
        }
    }
    s.vui = b.bit()?;
    if s.vui {
        // vui_parameters() up to timing (Annex E.1.1).
        if b.bit()? && b.u(8)? == 255 {
            b.u(16)?;
            b.u(16)?;
        }
        if b.bit()? {
            b.bit()?; // overscan_appropriate_flag
        }
        if b.bit()? {
            b.u(3)?;
            b.bit()?;
            if b.bit()? {
                b.u(24)?;
            }
        }
        if b.bit()? {
            b.ue()?;
            b.ue()?;
        }
        if b.bit()? {
            let n = b.u(32)?;
            let t = b.u(32)?;
            s.timing = Some((n, t));
            s.fixed_frame_rate = b.bit()?;
        }
    }
    Some(s)
}

/// slice_type of a slice from the bytes after its NAL header (H.264 §7.3.3).
fn slice_type(ebsp: &[u8]) -> Option<u8> {
    let d = rbsp(ebsp);
    let mut b = Bits::new(&d);
    b.ue()?; // first_mb_in_slice
    u8::try_from(b.ue()?).ok()
}

/// One NAL unit of an access unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Nal {
    /// Elementary-stream offset of the NAL header byte (the byte after 0x000001).
    pub(crate) off: u64,
    pub(crate) kind: u8,
    /// For slices (types 1 to 5): slice_type, once read.
    pub(crate) slice_type: Option<u8>,
}

impl Nal {
    /// A slice of an I or SI picture (slice_type 2, 4, 7 or 9) or of an IDR picture.
    pub(crate) fn intra(&self) -> bool {
        self.kind == NAL_IDR || self.slice_type.is_some_and(|t| t % 5 == 2 || t % 5 == 4)
    }

    pub(crate) fn vcl(&self) -> bool {
        (NAL_SLICE..=NAL_IDR).contains(&self.kind)
    }
}

/// What one access unit held.
#[derive(Debug, Clone, Default)]
pub(crate) struct AvcAu {
    /// Elementary-stream offset where it began: its delimiter's start code prefix, or the
    /// start of a PES packet's payload.
    pub(crate) start: u64,
    /// Where it ended.
    pub(crate) end: u64,
    /// It began at the start of a PES packet's payload.
    pub(crate) at_pes: bool,
    /// Its NAL units in order (at most 256).
    pub(crate) nals: Vec<Nal>,
    /// The SPS it carried, parsed.
    pub(crate) sps: Option<Sps>,
}

impl AvcAu {
    /// The first VCL NAL unit (the first slice of the primary picture).
    pub(crate) fn first_slice(&self) -> Option<&Nal> {
        self.nals.iter().find(|n| n.vcl())
    }

    /// NAL units of `kind` before the first slice.
    pub(crate) fn before_slice(&self, kind: u8) -> usize {
        self.nals
            .iter()
            .take_while(|n| !n.vcl())
            .filter(|n| n.kind == kind)
            .count()
    }

    /// A random access point by its content: an SPS and a PPS before an I or IDR picture.
    pub(crate) fn access_point(&self) -> bool {
        self.before_slice(NAL_SPS) > 0
            && self.before_slice(NAL_PPS) > 0
            && self.first_slice().is_some_and(Nal::intra)
    }

    /// The byte range of NAL unit `i` (from its start code prefix to the next one's).
    pub(crate) fn range(&self, i: usize) -> (u64, u64) {
        let s = self.nals[i].off.saturating_sub(3);
        let e = self
            .nals
            .get(i + 1)
            .map_or(self.end, |n| n.off.saturating_sub(3));
        (s, e)
    }
}

/// The AVC scanner.
#[derive(Debug, Clone, Default)]
pub(crate) struct Avc {
    zeros: u8,
    after_prefix: bool,
    /// The start code prefix just found had a `zero_byte` before it (H.264 §B.1.1).
    zero_byte: bool,
    cur: Option<AvcAu>,
    cap: Vec<u8>,
    cap_need: usize,
    cap_kind: u8,
    /// Access units finished and not yet taken.
    pub(crate) done: VecDeque<AvcAu>,
    /// The last SPS seen.
    pub(crate) sps: Option<Sps>,
    /// Access unit delimiters seen.
    pub(crate) auds: u64,
    /// Offsets of the delimiters' byte stream NAL units (their `zero_byte`, else their start
    /// code prefix) found by the last pushes: where their access units begin, for the buffer
    /// model (taken by the caller).
    pub(crate) aud_offs: Vec<u64>,
}

impl Avc {
    /// Forgets the scanning state (after lost packets); the last SPS stays.
    pub(crate) fn reset_scan(&mut self) {
        *self = Avc {
            sps: self.sps,
            auds: self.auds,
            ..Avc::default()
        };
    }

    /// A PES packet's payload starts at offset `off`: the access unit in progress ends.
    pub(crate) fn pes_start(&mut self, off: u64) {
        self.nal_end();
        self.close(off);
        self.cur = Some(AvcAu {
            start: off,
            end: off,
            at_pes: true,
            ..AvcAu::default()
        });
        self.zeros = 0;
        self.after_prefix = false;
    }

    /// Ends the access unit in progress at `off` (end of stream, or a PES start).
    pub(crate) fn close(&mut self, off: u64) {
        if let Some(mut au) = self.cur.take() {
            au.end = off.max(au.start);
            if !au.nals.is_empty() || au.end > au.start {
                if self.done.len() >= 64 {
                    self.done.pop_front();
                }
                self.done.push_back(au);
            }
        }
    }

    fn feed(&mut self, b: &[u8]) {
        if self.cap_need > 0 {
            let take = self.cap_need.min(b.len());
            self.cap.extend_from_slice(&b[..take]);
            self.cap_need -= take;
        }
    }

    /// The NAL unit in progress ends (its capture is complete).
    fn nal_end(&mut self) {
        if self.cap.is_empty() {
            return;
        }
        let cap = std::mem::take(&mut self.cap);
        self.cap_need = 0;
        match self.cap_kind {
            NAL_SPS => {
                if let Some(s) = parse_sps(&cap) {
                    self.sps = Some(s);
                    if let Some(au) = self.cur.as_mut() {
                        au.sps = Some(s);
                    }
                }
            }
            k if (1..=5).contains(&k) => {
                if let Some(n) = self.cur.as_mut().and_then(|au| au.nals.last_mut())
                    && n.vcl()
                {
                    n.slice_type = slice_type(&cap);
                }
            }
            _ => {}
        }
    }

    fn nal_start(&mut self, off: u64, header: u8) {
        if header & 0x80 != 0 {
            // forbidden_zero_bit set: not a NAL unit header; ignore.
            return;
        }
        let kind = header & 0x1F;
        if kind == NAL_AUD {
            self.auds += 1;
            // An access unit begins with the first byte of its first byte stream NAL unit,
            // which is the zero_byte before the start code prefix (H.264 §B.1.2: present for
            // the first NAL unit of an access unit; H.222.0 §2.1.3: an AVC access unit is one
            // "as defined for byte streams"). Counted with the access unit before, that byte
            // would make a whole access unit look one byte short when the next one arrives
            // only after its decoding time (a splice with a gap).
            let start = off.saturating_sub(if self.zero_byte { 4 } else { 3 });
            self.aud_offs.push(start);
            let fresh = self
                .cur
                .as_ref()
                .is_some_and(|au| au.at_pes && au.nals.is_empty());
            if !fresh {
                self.close(start);
                self.cur = Some(AvcAu {
                    start,
                    end: off,
                    ..AvcAu::default()
                });
            }
        }
        let au = self.cur.get_or_insert_with(|| AvcAu {
            start: off.saturating_sub(3),
            end: off,
            ..AvcAu::default()
        });
        if au.nals.len() < MAX_NALS {
            au.nals.push(Nal {
                off,
                kind,
                slice_type: None,
            });
        }
        self.cap_kind = kind;
        self.cap.clear();
        self.cap_need = match kind {
            NAL_SPS => SPS_CAPTURE,
            1..=5 => SLICE_CAPTURE,
            _ => 0,
        };
    }

    /// Scans `data`, whose first byte is at elementary-stream offset `base`.
    pub(crate) fn push(&mut self, data: &[u8], base: u64) {
        let n = data.len();
        let mut i = 0;
        let mut from = 0;
        while i < n {
            if self.after_prefix {
                self.after_prefix = false;
                self.feed(&data[from..i]);
                self.nal_end();
                self.nal_start(base + i as u64, data[i]);
                self.zeros = u8::from(data[i] == 0);
                i += 1;
                from = i;
                continue;
            }
            match data[i..].iter().position(|&b| b == 1) {
                None => {
                    let tail = data[i..].iter().rev().take_while(|&&b| b == 0).count();
                    self.zeros = if tail == n - i {
                        (usize::from(self.zeros) + tail).min(3) as u8
                    } else {
                        tail.min(3) as u8
                    };
                    break;
                }
                Some(k) => {
                    let j = i + k;
                    let run = data[i..j].iter().rev().take_while(|&&b| b == 0).count();
                    let run = if run == k {
                        run + usize::from(self.zeros)
                    } else {
                        run
                    };
                    self.zeros = 0;
                    if run >= 2 {
                        self.after_prefix = true;
                        self.zero_byte = run >= 3;
                    }
                    i = j + 1;
                }
            }
        }
        self.feed(&data[from.min(n)..]);
        if self.cap_need == 0 && !self.cap.is_empty() {
            self.nal_end();
        }
        if let Some(au) = self.cur.as_mut() {
            au.end = base + n as u64;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An SPS of High profile, level 4.0, 4:2:0, VUI with timing 1001/60000 (as a
    /// conformant encoder writes it), checked field by field.
    fn sps_bytes() -> Vec<u8> {
        // Written bit by bit from H.264 §7.3.2.1.1.
        let mut bits: Vec<bool> = Vec::new();
        let mut put = |v: u64, n: u32| {
            for k in (0..n).rev() {
                bits.push((v >> k) & 1 == 1);
            }
        };
        let ue = |put: &mut dyn FnMut(u64, u32), v: u64| {
            let x = v + 1;
            let len = 64 - x.leading_zeros();
            put(0, len - 1);
            put(x, len);
        };
        put(100, 8);
        put(0, 8);
        put(40, 8);
        ue(&mut put, 0); // sps id
        ue(&mut put, 1); // chroma 4:2:0
        ue(&mut put, 0);
        ue(&mut put, 0);
        put(0, 1);
        put(0, 1); // no scaling matrix
        ue(&mut put, 0); // log2_max_frame_num_minus4
        ue(&mut put, 2); // poc type 2
        ue(&mut put, 1); // refs
        put(0, 1); // gaps
        ue(&mut put, 119);
        ue(&mut put, 67);
        put(1, 1); // frame_mbs_only
        put(1, 1); // direct_8x8
        put(1, 1); // cropping
        ue(&mut put, 0);
        ue(&mut put, 0);
        ue(&mut put, 0);
        ue(&mut put, 4);
        put(1, 1); // vui
        put(1, 1);
        put(1, 8); // aspect_ratio_idc 1
        put(0, 1); // overscan
        put(1, 1);
        put(5, 3);
        put(0, 1);
        put(1, 1);
        put(0x01_01_01, 24);
        put(0, 1); // chroma loc
        put(1, 1); // timing
        put(1001, 32);
        put(60000, 32);
        put(1, 1);
        put(1, 1); // rbsp stop bit
        while !bits.len().is_multiple_of(8) {
            bits.push(false);
        }
        let rbsp: Vec<u8> = bits
            .chunks(8)
            .map(|c| c.iter().fold(0u8, |a, &b| (a << 1) | u8::from(b)))
            .collect();
        // emulation_prevention_three_byte after two zeros before a byte up to 3 (§7.4.1).
        let mut out = Vec::new();
        let mut zeros = 0;
        for b in rbsp {
            if zeros >= 2 && b <= 3 {
                out.push(3);
                zeros = 0;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            out.push(b);
        }
        out
    }

    #[test]
    fn sps_fields() {
        let s = parse_sps(&sps_bytes()).unwrap();
        assert_eq!(
            (s.profile_idc, s.level_idc, s.chroma_format_idc),
            (100, 40, 1)
        );
        assert!(s.vui && s.frame_mbs_only && !s.gaps_allowed && s.fixed_frame_rate);
        assert_eq!(s.timing, Some((1001, 60000)));
    }

    #[test]
    fn access_units_from_delimiters_in_any_chunking() {
        let mut es = vec![0, 0, 0, 1, 0x09, 0xF0, 0, 0, 1, 0x67];
        es.extend(sps_bytes());
        es.extend_from_slice(&[0, 0, 1, 0x68, 0xCE, 0x38, 0x80]);
        es.extend_from_slice(&[0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x21]);
        es.extend(std::iter::repeat_n(0x55, 50));
        // the second access unit's zero_byte (H.264 §B.1.2) is its first byte
        let second = es.len() as u64;
        es.extend_from_slice(&[0, 0, 0, 1, 0x09, 0x30, 0, 0, 1, 0x41, 0x9A, 0x00]);
        es.extend(std::iter::repeat_n(0x55, 20));
        let at = second as usize;
        for split in [
            1usize,
            3,
            4,
            9,
            11,
            30,
            60,
            75,
            at,
            at + 1,
            at + 2,
            at + 3,
            at + 4,
        ] {
            let mut a = Avc::default();
            a.pes_start(0);
            a.push(&es[..split], 0);
            a.push(&es[split..], split as u64);
            a.close(es.len() as u64);
            assert_eq!(a.aud_offs, vec![0, second], "split {split}");
            let aus: Vec<AvcAu> = a.done.drain(..).collect();
            assert_eq!(aus.len(), 2, "split {split}");
            assert_eq!(
                (aus[0].end, aus[1].start),
                (second, second),
                "split {split}"
            );
            let kinds: Vec<u8> = aus[0].nals.iter().map(|n| n.kind).collect();
            assert_eq!(kinds, vec![9, 7, 8, 5], "split {split}");
            assert!(aus[0].access_point());
            assert_eq!(aus[0].sps.map(|s| s.level_idc), Some(40));
            assert_eq!(aus[0].first_slice().and_then(|n| n.slice_type), Some(7));
            assert_eq!(aus[1].nals[1].slice_type, Some(5), "P slice, split {split}");
            assert!(!aus[1].access_point());
        }
    }
}
