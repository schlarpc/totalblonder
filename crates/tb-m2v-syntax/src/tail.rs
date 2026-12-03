//! Repeats of the last picture of a stream that another encoder coded: the pictures that
//! continue its picture cadence after its last access unit (a stream switch on the server,
//! or a picture that did not come in time, that must not leave a hole in the cadence).
//!
//! A repeat is a P frame picture whose every macroblock copies the co-located one of the
//! forward reference ([`crate::headers::write_skip_slices`]): the forward reference of a P
//! picture is the last I or P picture decoded (a frame, or the two fields of a field-picture
//! pair, §7.6.3.5), which is the stream's last picture in display order (H.262 §7.6.3.5;
//! Annex C: an I or P picture is output when the next one is decoded). So the repeats show
//! the stream's last picture again, a frame period each, in the same sequence and GOP:
//! temporal_reference counts on in the GOP (§6.3.9), the field parity goes on (§6.3.10: a
//! frame picture's first field is the one after the last field shown). A frame picture may
//! follow field pictures in an interlaced sequence (§6.1.1.4).
//!
//! [`Tail`] reads the stream's headers as its access units go by and says whether repeats can
//! be made valid in it. [`Tail::repeats`] makes a run of repeats in a stream whose vbv_delay
//! is 0xFFFF and that has frame pictures only (the switch fill of the server's hub).
//! [`Tail::repeat_at`] makes one repeat at a given decoding time, in any stream with a
//! sequence header, frame or complete field pairs, and either kind of vbv_delay: a coded one
//! gets a value of its own that keeps Annex C.3.1 (below).
//!
//! **vbv_delay of a repeat** (H.262 §6.3.9, Annex C.3.1). With vbv_delay coded, picture `n`'s
//! bits enter the VBV at the rate `R(n) = d*(n) / (τ(n) − τ(n+1) + t(n+1) − t(n))`, which must
//! be positive and at most the sequence's bit_rate; `d*(n)` is the bits from picture `n`'s
//! start code to the next one, `τ` the vbv_delay, `t` the decoding time. All of picture `n`
//! must be in the buffer by `t(n)` (C.6): the next start code arrives at `t(n+1) − τ(n+1)`,
//! so `τ(n+1) ≥ t(n+1) − t(n)`. A repeat `n+1` after picture `n` therefore takes any
//! `τ(n+1)` in `[t(n+1) − t(n), τ(n) + t(n+1) − t(n) − d*(n) / bit_rate]`, an interval that
//! is not empty when picture `n` itself arrived at most at bit_rate in its own vbv_delay.
//! The repeat takes the value nearest to `τ(n)` in it, and at most 45 000 (0.5 s, A/53-4
//! §6.1.5, SCTE 43 §7.1.5): a run of repeats keeps the stream's own delay, its tiny pictures
//! arriving at a low rate, and the buffer holds less than before (C.5).

use crate::PicType;
use crate::bits::BitWriter;
use crate::headers::write_skip_slices;

/// Why a stream cannot be continued with repeats.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TailError {
    /// No sequence header or no picture seen.
    #[error("no sequence header and picture of the stream seen")]
    Unknown,
    /// A field picture (only frame pictures are repeated).
    #[error("the stream has field pictures (H.262 §6.3.10)")]
    FieldPictures,
    /// A vbv_delay other than 0xFFFF.
    #[error("the stream codes vbv_delay: a repeat would need its own (H.262 §6.3.9, Annex C.3.1)")]
    CodedVbvDelay,
    /// The repeat cannot be three fields long where one is asked for.
    #[error("repeat_first_field is not allowed in this sequence (H.262 §6.3.10)")]
    NoThreeFields,
    /// The last picture is the first field of a pair.
    #[error("the last picture is the first field of a pair (H.262 §6.1.1.4)")]
    UnpairedField,
    /// The stream ended its sequence.
    #[error("the stream ended its sequence (H.262 §6.2.2)")]
    Ended,
    /// No vbv_delay keeps Annex C.3.1 for a repeat at that time.
    #[error("no vbv_delay of a repeat keeps H.262 Annex C.3.1")]
    VbvDelay,
}

/// The last picture shown of the stream so far (the one of the latest PTS).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shown {
    /// Its presentation time, in the caller's units.
    pub pts: i64,
    /// top_field_first.
    pub tff: bool,
    /// repeat_first_field.
    pub rff: bool,
    /// progressive_frame.
    pub progressive_frame: bool,
}

/// What a stream's headers said, read access unit by access unit ([`Tail::push`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tail {
    width: u32,
    height: u32,
    frame_rate_code: u8,
    /// frame_rate_extension_n and _d (sequence_extension).
    frame_rate_ext: (u8, u8),
    progressive_sequence: bool,
    low_delay: bool,
    /// bit_rate, bit/s (bit_rate_value with its extension, units of 400 bit/s).
    bit_rate: u64,
    seq: bool,
    field_pictures: bool,
    coded_vbv_delay: bool,
    /// The largest temporal_reference of the current GOP, counted on past 1023.
    max_tref: Option<u32>,
    last: Option<Shown>,
    /// The last field picture was the first of its pair.
    open_field: bool,
    /// The stream's last access unit ended the sequence.
    ended: bool,
    /// The last picture in decoding order: its vbv_delay, its decoding time (27 MHz, if
    /// given) and the bits from its picture start code to the end of its access unit.
    last_vbv: u32,
    last_dts: Option<i64>,
    last_bits: u64,
}

/// One picture's header fields, as [`Tail::push`] reads them.
#[derive(Clone, Copy, Debug, Default)]
struct Pic {
    tref: u32,
    vbv_delay: u32,
    at: usize,
    ext: Option<(bool, bool, bool, u8)>,
}

/// Whether the first field an access unit shows is the top field: its first picture's
/// top_field_first (a frame picture) or picture_structure (a field picture), from the
/// picture coding extension (H.262 §6.3.10). `None` without one, or in a progressive
/// sequence's frame (progressive_frame with repeat_first_field and top_field_first 0 or 1 is
/// not about fields: the caller knows the sequence).
pub fn first_field_top(data: &[u8]) -> Option<bool> {
    let mut i = 0;
    let mut picture = false;
    while i + 4 <= data.len() {
        if data[i] != 0 || data[i + 1] != 0 || data[i + 2] != 1 {
            i += 1;
            continue;
        }
        let b = &data[i + 4..];
        match data[i + 3] {
            0x00 => picture = true,
            0xB5 if picture && bits(b, 0, 4) == 8 => {
                let structure = bits(b, 22, 2);
                return Some(if structure == 3 {
                    bits(b, 24, 1) == 1
                } else {
                    structure == 1
                });
            }
            _ => {}
        }
        i += 4;
    }
    None
}

/// The value of `n` bits of `d` from bit `at` (most significant first), 0 past the end.
fn bits(d: &[u8], at: usize, n: usize) -> u32 {
    let mut v = 0u32;
    for k in at..at + n {
        let b = d.get(k / 8).map_or(0, |x| (x >> (7 - k % 8)) & 1);
        v = (v << 1) | u32::from(b);
    }
    v
}

/// The STC rate: decoding times given to [`Tail::push_at`] and [`Tail::repeat_at`] are in
/// 27 MHz ticks.
const HZ: i64 = 27_000_000;

impl Tail {
    /// An empty tail: nothing seen.
    pub fn new() -> Self {
        Self::default()
    }

    /// The next access unit of the stream in decoding order (its bytes, its presentation
    /// time in any unit the caller keeps).
    pub fn push(&mut self, data: &[u8], pts: i64) {
        self.read(data, pts, None);
    }

    /// The next access unit of the stream in decoding order, with its presentation and
    /// decoding times in 27 MHz ticks (what [`Tail::repeat_at`] needs for vbv_delay). A
    /// repeat that was sent is given back here too.
    pub fn push_at(&mut self, data: &[u8], pts: i64, dts: i64) {
        self.read(data, pts, Some(dts));
    }

    fn read(&mut self, data: &[u8], pts: i64, dts: Option<i64>) {
        let mut pics: Vec<Pic> = Vec::new();
        let mut i = 0;
        let mut ended = false;
        while i + 4 <= data.len() {
            if data[i] != 0 || data[i + 1] != 0 || data[i + 2] != 1 {
                i += 1;
                continue;
            }
            let code = data[i + 3];
            let b = &data[i + 4..];
            match code {
                0xB3 => {
                    self.width = bits(b, 0, 12);
                    self.height = bits(b, 12, 12);
                    self.frame_rate_code = bits(b, 28, 4) as u8;
                    self.bit_rate = u64::from(bits(b, 32, 18)) * 400;
                    self.seq = true;
                    ended = false;
                }
                0xB5 if bits(b, 0, 4) == 1 => {
                    // sequence_extension (§6.2.2.3)
                    self.progressive_sequence = bits(b, 12, 1) == 1;
                    let ext = u64::from(bits(b, 19, 12));
                    self.bit_rate = (self.bit_rate / 400 + (ext << 18)) * 400;
                    self.low_delay = bits(b, 40, 1) == 1;
                    self.frame_rate_ext = (bits(b, 41, 2) as u8, bits(b, 43, 5) as u8);
                }
                0xB5 if bits(b, 0, 4) == 8 => {
                    if let Some(p) = pics.last_mut() {
                        // f_codes (16), intra_dc_precision (2), then these
                        let structure = bits(b, 22, 2) as u8;
                        let tff = bits(b, 24, 1) == 1;
                        let rff = bits(b, 30, 1) == 1;
                        let prog = bits(b, 32, 1) == 1;
                        p.ext = Some((tff, rff, prog, structure));
                    }
                }
                // (an end code before a sequence header ends the sequence before this one)
                0xB7 => ended = true,
                0xB8 => self.max_tref = None,
                0x00 => {
                    pics.push(Pic {
                        tref: bits(b, 0, 10),
                        vbv_delay: bits(b, 13, 16),
                        at: i,
                        ext: None,
                    });
                }
                _ => {}
            }
            // (slice data holds no start code prefix: the scan goes on to the next one)
            i += 4;
        }
        let Some(&p) = pics.first() else { return };
        self.ended = ended;
        let structure_of = |p: &Pic| p.ext.map_or(3, |e| e.3);
        for q in &pics {
            // (counted on past 1023: temporal_reference is modulo 1024, §6.3.9, and a long run
            // of repeats in one GOP wraps it)
            let t = match self.max_tref {
                None => q.tref,
                Some(m) => {
                    let base = m & !1023;
                    let c = base + q.tref;
                    if c + 512 < m {
                        c + 1024
                    } else if c > m + 512 && c >= 1024 {
                        c - 1024
                    } else {
                        c
                    }
                }
            };
            self.max_tref = Some(self.max_tref.map_or(t, |m| m.max(t)));
            if q.vbv_delay != 0xFFFF {
                self.coded_vbv_delay = true;
            }
        }
        let fields = pics.iter().filter(|q| structure_of(q) != 3).count();
        if fields > 0 {
            self.field_pictures = true;
        }
        // a field picture that completes the pair the last access unit began
        let completes = self.open_field && fields > 0;
        self.open_field = (usize::from(self.open_field) + fields) % 2 == 1;
        if let (Some(last), Some(t)) = (pics.last(), dts) {
            // the last picture in decoding order: a second field is decoded a field period
            // after the first (Annex C)
            let field = self
                .frame_period()
                .map_or(0, |(n, d)| HZ * n as i64 / d as i64 / 2);
            let second = if fields >= 2 { field } else { 0 };
            self.last_dts = Some(t + second);
            self.last_vbv = last.vbv_delay;
            self.last_bits = (data.len().saturating_sub(last.at) as u64) * 8;
        } else {
            self.last_dts = None;
        }
        if completes && fields == 1 {
            return;
        }
        let (tff, rff, prog, structure) = p.ext.unwrap_or((true, false, true, 3));
        // a field pair is shown first field first: its parity is the first field's
        let tff = if structure == 3 { tff } else { structure == 1 };
        if self.last.is_none_or(|l| pts > l.pts) {
            self.last = Some(Shown {
                pts,
                tff,
                rff: rff && structure == 3,
                progressive_frame: prog && structure == 3,
            });
        }
    }

    /// The frame period as (seconds numerator, denominator): frame_rate_value with its
    /// extension (§6.3.3, Table 6-4).
    pub fn frame_period(&self) -> Option<(u64, u64)> {
        let (n, d) = crate::profile::frame_rate_value(self.frame_rate_code)?;
        let (en, ed) = self.frame_rate_ext;
        Some((
            u64::from(d) * (u64::from(ed) + 1),
            u64::from(n) * (u64::from(en) + 1),
        ))
    }

    /// low_delay of the sequence: no B pictures, and a picture is shown when it is decoded.
    pub fn low_delay(&self) -> bool {
        self.low_delay
    }

    /// The last picture shown so far.
    pub fn last(&self) -> Option<Shown> {
        self.last
    }

    /// Fields the last picture is shown for (2 or 3; frames 1 to 3 of a progressive
    /// sequence count as 2, 4 and 6).
    pub fn last_fields(&self) -> Option<u32> {
        let l = self.last?;
        Some(match (self.progressive_sequence, l.rff, l.tff) {
            (false, false, _) | (true, false, _) => 2,
            (false, true, _) => 3,
            (true, true, false) => 4,
            (true, true, true) => 6,
        })
    }

    /// Whether the first field after the last picture is the top field (an interlaced
    /// sequence); `None` for a progressive one or before a picture.
    pub fn next_top(&self) -> Option<bool> {
        let l = self.last?;
        if self.progressive_sequence {
            return None;
        }
        Some(if l.rff { !l.tff } else { l.tff })
    }

    /// Whether repeats can be made in the stream with [`Tail::repeats`].
    pub fn check(&self) -> Result<(), TailError> {
        if !self.seq || self.last.is_none() {
            return Err(TailError::Unknown);
        }
        if self.field_pictures {
            return Err(TailError::FieldPictures);
        }
        if self.coded_vbv_delay {
            return Err(TailError::CodedVbvDelay);
        }
        Ok(())
    }

    /// Whether a repeat can follow the stream now with [`Tail::repeat_at`] (its vbv_delay
    /// is found when its time is known).
    pub fn check_at(&self) -> Result<(), TailError> {
        if !self.seq || self.last.is_none() {
            return Err(TailError::Unknown);
        }
        if self.ended {
            return Err(TailError::Ended);
        }
        if self.open_field {
            return Err(TailError::UnpairedField);
        }
        if self.coded_vbv_delay && self.last_dts.is_none() {
            return Err(TailError::Unknown);
        }
        Ok(())
    }

    /// One repeat (two fields, a frame period) that follows the stream now, decoded at `dts`
    /// (27 MHz ticks, after the last access unit's): temporal_reference and the parity go
    /// on, and vbv_delay is 0xFFFF or, in a stream that codes it, the value of the module
    /// documentation. Give it back to [`Tail::push_at`] when it is sent.
    pub fn repeat_at(&self, dts: i64) -> Result<Vec<u8>, TailError> {
        self.repeat_shaped(dts, false)
    }

    /// Whether a repeat may be three fields long here ([`Tail::repeat_shaped`]): an
    /// interlaced sequence at a frame rate that allows repeat_first_field (H.262 Table 8-7).
    pub fn three_fields_allowed(&self) -> bool {
        !self.progressive_sequence
            && crate::profile::repeat_first_field_allowed(self.frame_rate_code, false)
    }

    /// [`Tail::repeat_at`], shown for three fields when `three` (repeat_first_field 1 with
    /// progressive_frame 1): the field after it is then the other one, which a stream that
    /// goes on at a picture of the other parity needs (H.262 §7.12). Refused with
    /// [`TailError::NoThreeFields`] where the sequence does not allow it.
    pub fn repeat_shaped(&self, dts: i64, three: bool) -> Result<Vec<u8>, TailError> {
        self.check_at()?;
        if three && !self.three_fields_allowed() {
            return Err(TailError::NoThreeFields);
        }
        let vbv = if self.coded_vbv_delay {
            let last = self.last_dts.ok_or(TailError::Unknown)?;
            // in 90 kHz units
            let dt = (dts - last).max(0) / 300;
            let need = (self.last_bits + 32) * 90_000;
            let rate = self.bit_rate.max(1);
            let hi = i64::from(self.last_vbv) + dt - need.div_ceil(rate) as i64 - 1;
            let lo = dt;
            if lo > hi {
                return Err(TailError::VbvDelay);
            }
            let v = i64::from(self.last_vbv).min(45_000).clamp(lo, hi);
            if !(0..0xFFFF).contains(&v) {
                return Err(TailError::VbvDelay);
            }
            v as u32
        } else {
            0xFFFF
        };
        Ok(self.picture(
            self.max_tref.map_or(0, |t| t + 1),
            vbv,
            three,
            self.next_top(),
        ))
    }

    /// `n` repeat pictures, each a complete access unit (picture header, picture coding
    /// extension, slices), in order. Each is a frame period long (two fields), except the
    /// first when `first_three_fields` (repeat_first_field 1 with progressive_frame 1, in an
    /// interlaced sequence at a frame rate that allows it): that one moves the parity and the
    /// cadence by a field. The parity follows the stream's ([`Tail::next_top`]).
    pub fn repeats(&self, n: usize, first_three_fields: bool) -> Result<Vec<Vec<u8>>, TailError> {
        self.check()?;
        if first_three_fields
            && (self.progressive_sequence
                || !crate::profile::repeat_first_field_allowed(self.frame_rate_code, false))
        {
            return Err(TailError::NoThreeFields);
        }
        let mut top = self.next_top();
        let tref0 = self.max_tref.map_or(0, |t| t + 1);
        let mut out = Vec::with_capacity(n);
        for (k, tref) in (0..n).zip(tref0..) {
            let three = k == 0 && first_three_fields;
            out.push(self.picture(tref, 0xFFFF, three, top));
            if three {
                top = top.map(|t| !t);
            }
        }
        Ok(out)
    }

    /// A repeat picture: picture header, picture coding extension, skipped slices.
    fn picture(&self, tref: u32, vbv_delay: u32, three: bool, top: Option<bool>) -> Vec<u8> {
        let mbw = self.width.div_ceil(16);
        let mbh = if self.progressive_sequence {
            self.height.div_ceil(16)
        } else {
            2 * self.height.div_ceil(32)
        };
        let mut au = Vec::new();
        {
            let mut b = BitWriter::new(&mut au);
            b.start(0x00); // picture_header (6.2.3)
            b.put(tref & 1023, 10); // temporal_reference
            b.put(u32::from(PicType::P.code()), 3);
            b.put(vbv_delay & 0xFFFF, 16); // vbv_delay
            b.put(0, 1); // full_pel_forward_vector
            b.put(7, 3); // forward_f_code
            b.put(0, 1); // extra_bit_picture
            b.start(0xB5); // picture_coding_extension (6.2.3.1)
            b.put(8, 4);
            b.put(1, 4); // f_code[0][0]: the vectors are zero
            b.put(1, 4); // f_code[0][1]
            b.put(15, 4); // f_code[1][0]: no backward prediction
            b.put(15, 4); // f_code[1][1]
            b.put(0, 2); // intra_dc_precision
            b.put(3, 2); // picture_structure: frame picture
            // top_field_first: the parity goes on; in a progressive sequence 0 (no
            // repeat)
            b.put(
                u32::from(!self.progressive_sequence && top.unwrap_or(false)),
                1,
            );
            b.put(1, 1); // frame_pred_frame_dct
            b.put(0, 1); // concealment_motion_vectors
            b.put(0, 1); // q_scale_type
            b.put(0, 1); // intra_vlc_format
            b.put(0, 1); // alternate_scan
            b.put(u32::from(three), 1); // repeat_first_field
            let prog = u32::from(self.progressive_sequence || three);
            b.put(prog, 1); // chroma_420_type
            b.put(prog, 1); // progressive_frame
            b.put(0, 1); // composite_display_flag
            b.align();
        }
        write_skip_slices(&mut au, mbw, mbh, PicType::P, true);
        au
    }
}

/// Sets broken_link in the GOP header of an access unit whose GOP is open (closed_gop 0,
/// H.262 §6.3.8): the B pictures before its I picture in display order refer to a picture
/// that is not the one they were coded against (repeats came between), and a decoder may
/// drop them. Returns whether the access unit has a GOP header.
pub fn mark_broken_link(data: &mut [u8]) -> bool {
    let Some(at) = data.windows(4).position(|w| w == [0, 0, 1, 0xB8]) else {
        return false;
    };
    // time_code (25 bits), closed_gop, broken_link
    let closed = data.get(at + 7).is_some_and(|b| b & 0x40 != 0);
    if !closed && let Some(b) = data.get_mut(at + 7) {
        *b |= 0x20;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headers::{PicInfo, SeqInfo, write_headers};
    use crate::profile::{Profile, SeqConfig, check};

    fn seq(interlaced: bool) -> SeqInfo {
        let c = SeqConfig {
            width: 720,
            height: 480,
            fps_n: 30_000,
            fps_d: 1001,
            interlaced,
            aspect: 2,
            max_bitrate: 6_000_000,
            vbv_bits: 112 * 16_384,
            color: None,
        };
        SeqInfo {
            width: 720,
            height: 480,
            interlaced,
            par: check(&c, Profile::Scte43Qam256).unwrap(),
        }
    }

    fn pic(t: PicType, disp: u64, tff: bool, rff: bool, prog: bool) -> PicInfo {
        PicInfo {
            pic_type: t,
            disp,
            time: 0,
            tref_base: 0,
            f_code: [[3; 2]; 2],
            tff,
            rff,
            frame_pred_frame_dct: true,
            intra_vlc_format: true,
            alt_scan: false,
            progressive_frame: prog,
        }
    }

    /// A GOP read as it goes: the last picture shown is the one of the latest PTS (the P
    /// after two B pictures), its parity and the GOP's temporal_reference are where repeats
    /// go on; a 3-field picture moves the parity.
    #[test]
    fn repeats_continue_the_gop_and_the_parity() {
        let s = seq(true);
        let mut t = Tail::new();
        // I0 P3 B1 B2 (temporal_reference 0, 3, 1, 2), the P 3 fields (soft telecine)
        for (k, (ty, disp, pts, rff)) in [
            (PicType::I, 0, 0, false),
            (PicType::P, 3, 3, true),
            (PicType::B, 1, 1, false),
            (PicType::B, 2, 2, false),
        ]
        .into_iter()
        .enumerate()
        {
            let mut au = Vec::new();
            write_headers(
                &mut au,
                &s,
                &pic(ty, disp, true, rff, rff),
                k == 0,
                k == 0,
                &[],
            );
            t.push(&au, pts);
        }
        assert_eq!(t.check(), Ok(()));
        let l = t.last().unwrap();
        assert_eq!((l.pts, l.rff), (3, true));
        assert_eq!(t.last_fields(), Some(3));
        // after a top-first 3-field picture the bottom field is next
        assert_eq!(t.next_top(), Some(false));
        let r = t.repeats(3, true).unwrap();
        assert_eq!(r.len(), 3);
        for (k, au) in r.iter().enumerate() {
            assert_eq!(&au[..4], &[0, 0, 1, 0]);
            // temporal_reference 4, 5, 6; P
            assert_eq!(bits(&au[4..], 0, 10), 4 + k as u32);
            assert_eq!(bits(&au[4..], 10, 3), 2);
            let ext = au
                .windows(5)
                .position(|w| w == [0, 0, 1, 0xB5, 0x81])
                .unwrap();
            let e = &au[ext + 4..];
            let (tff, rff, prog) = (bits(e, 24, 1), bits(e, 30, 1), bits(e, 32, 1));
            // the first: bottom first, 3 fields; then top first, 2 fields
            let want = if k == 0 { (0, 1, 1) } else { (1, 0, 0) };
            assert_eq!((tff, rff, prog), want, "{k}");
            // 30 slices (2 × 480/32)
            let slices = au
                .windows(4)
                .filter(|w| w[..3] == [0, 0, 1] && (1..=0xAF).contains(&w[3]))
                .count();
            assert_eq!(slices, 30);
        }
        // a 3-field repeat is not possible in a progressive sequence
        let mut p = Tail::new();
        let mut au = Vec::new();
        write_headers(
            &mut au,
            &seq(false),
            &pic(PicType::I, 0, false, false, true),
            true,
            true,
            &[],
        );
        p.push(&au, 0);
        assert_eq!(p.repeats(1, true), Err(TailError::NoThreeFields));
        assert_eq!(p.repeats(2, false).unwrap().len(), 2);
    }

    /// What repeats cannot be made in: a coded vbv_delay, nothing seen.
    #[test]
    fn refused_where_repeats_would_not_be_valid() {
        assert_eq!(Tail::new().check(), Err(TailError::Unknown));
        let mut au = Vec::new();
        write_headers(
            &mut au,
            &seq(true),
            &pic(PicType::I, 0, true, false, false),
            true,
            true,
            &[],
        );
        // vbv_delay is bits 13..29 after the picture start code
        let at = au.windows(4).position(|w| w == [0, 0, 1, 0]).unwrap() + 4;
        au[at + 1] &= 0xF8; // clears the top 3 bits of vbv_delay
        let mut t = Tail::new();
        t.push(&au, 0);
        assert_eq!(t.check(), Err(TailError::CodedVbvDelay));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests")]
mod repeat_at_tests {
    use super::*;
    use crate::headers::{PicInfo, SeqInfo, write_headers};
    use crate::profile::{Profile, SeqConfig, check};

    const FRAME: i64 = 900_900;

    fn seq() -> SeqInfo {
        let c = SeqConfig {
            width: 720,
            height: 480,
            fps_n: 30_000,
            fps_d: 1001,
            interlaced: true,
            aspect: 2,
            max_bitrate: 6_000_000,
            vbv_bits: 112 * 16_384,
            color: None,
        };
        SeqInfo {
            width: 720,
            height: 480,
            interlaced: true,
            par: check(&c, Profile::Scte43Qam256).unwrap(),
        }
    }

    fn picture(t: PicType, tff: bool) -> Vec<u8> {
        let mut au = Vec::new();
        let p = PicInfo {
            pic_type: t,
            disp: 0,
            time: 0,
            tref_base: 0,
            f_code: [[3; 2]; 2],
            tff,
            rff: false,
            frame_pred_frame_dct: true,
            intra_vlc_format: true,
            alt_scan: false,
            progressive_frame: false,
        };
        write_headers(&mut au, &seq(), &p, true, true, &[]);
        au
    }

    /// Offset of the start code of picture `k` of `au`.
    fn psc(au: &[u8], k: usize) -> usize {
        au.windows(4)
            .enumerate()
            .filter(|(_, w)| *w == [0, 0, 1, 0])
            .nth(k)
            .unwrap()
            .0
    }

    /// Offset of the start code of the picture coding extension.
    fn coding_ext(au: &[u8]) -> usize {
        au.windows(5)
            .position(|w| w[..4] == [0, 0, 1, 0xB5] && w[4] >> 4 == 8)
            .unwrap()
    }

    fn set_bits(d: &mut [u8], at: usize, n: usize, v: u32) {
        for k in 0..n {
            let bit = ((v >> (n - 1 - k)) & 1) as u8;
            let i = at + k;
            d[i / 8] = (d[i / 8] & !(0x80 >> (i % 8))) | (bit << (7 - i % 8));
        }
    }

    fn vbv_of(au: &[u8]) -> u32 {
        bits(&au[psc(au, 0) + 4..], 13, 16)
    }

    /// A stream that codes vbv_delay: each repeat's value keeps the rate of Annex C.3.1
    /// positive and at most bit_rate, its picture whole in the buffer at its decoding time,
    /// and the delay at most 0.5 s.
    #[test]
    fn coded_vbv_delay_follows_annex_c() {
        let mut au = picture(PicType::I, true);
        // bytes that stand for the picture's slices
        au.extend(std::iter::repeat_n(0x55u8, 40_000));
        let at = psc(&au, 0);
        set_bits(&mut au[at + 4..], 13, 16, 27_000); // 300 ms
        let mut t = Tail::new();
        t.push_at(&au, 3 * FRAME, 0);
        assert_eq!(t.check(), Err(TailError::CodedVbvDelay));
        assert_eq!(t.check_at(), Ok(()));
        let rate = 6_000_000f64;
        let mut tau = 27_000f64;
        let mut dts = 0i64;
        let mut bits_n = (au.len() - at) as f64 * 8.0;
        for k in 1..=20 {
            let next = k * FRAME;
            let r = t.repeat_at(next).unwrap();
            let v = f64::from(vbv_of(&r));
            let dt = (next - dts) as f64 / 300.0;
            let rn = bits_n * 90_000.0 / (tau - v + dt);
            assert!(rn > 0.0 && rn <= rate, "repeat {k}: R(n) = {rn}");
            assert!(v >= dt && v <= 45_000.0, "repeat {k}: vbv_delay {v}");
            t.push_at(&r, next + FRAME, next);
            tau = v;
            dts = next;
            bits_n = r.len() as f64 * 8.0;
        }
    }

    /// Field pictures: a repeat after a complete pair (a frame picture, the parity of the
    /// pair's first field), none after a first field alone.
    #[test]
    fn field_pairs() {
        let mut au = picture(PicType::I, false);
        let ext = coding_ext(&au);
        // picture_structure: bottom field (2)
        set_bits(&mut au[ext + 4..], 22, 2, 2);
        let mut t = Tail::new();
        t.push(&au, 0);
        assert_eq!(t.check_at(), Err(TailError::UnpairedField));
        // its second field, a top field picture, in the next access unit
        let mut second = au[psc(&au, 0)..].to_vec();
        let e2 = coding_ext(&second);
        set_bits(&mut second[e2 + 4..], 22, 2, 1);
        t.push(&second, 0);
        assert_eq!(t.check_at(), Ok(()));
        // bottom first: the next frame begins with the bottom field
        assert_eq!(t.next_top(), Some(false));
        let r = t.repeat_at(FRAME).unwrap();
        assert_eq!(vbv_of(&r), 0xFFFF);
        // after an end of sequence, none
        let mut end = picture(PicType::I, true);
        end.extend_from_slice(&[0, 0, 1, 0xB7]);
        t.push(&end, 1);
        assert_eq!(t.check_at(), Err(TailError::Ended));
    }

    /// A run of repeats longer than 1024 pictures in one GOP: temporal_reference goes on
    /// modulo 1024 (§6.3.9), it does not stick at the wrap.
    #[test]
    fn temporal_reference_wraps() {
        let mut t = Tail::new();
        t.push_at(&picture(PicType::I, true), FRAME, 0);
        for k in 1..1100i64 {
            let r = t.repeat_at(k * FRAME).unwrap();
            let tref = bits(&r[psc(&r, 0) + 4..], 0, 10);
            assert_eq!(i64::from(tref), k % 1024, "repeat {k}");
            t.push_at(&r, (k + 1) * FRAME, k * FRAME);
        }
    }

    #[test]
    fn broken_link_on_an_open_gop() {
        let mut au = vec![0, 0, 1, 0xB8, 0x00, 0x08, 0x00, 0x00, 0, 0, 1, 0];
        assert!(mark_broken_link(&mut au));
        assert_eq!(au[7], 0x20);
        let mut closed = vec![0, 0, 1, 0xB8, 0x00, 0x08, 0x00, 0x40];
        assert!(mark_broken_link(&mut closed));
        assert_eq!(closed[7], 0x40);
        assert!(!mark_broken_link(&mut [0, 0, 1, 0]));
    }
}
