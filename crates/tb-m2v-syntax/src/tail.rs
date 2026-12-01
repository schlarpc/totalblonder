//! Repeats of the last picture of a stream that another encoder coded: the pictures that
//! continue its picture cadence after its last access unit (a stream switch on the server
//! that must not leave a hole in the cadence).
//!
//! A repeat is a P frame picture whose every macroblock copies the co-located one of the
//! forward reference ([`crate::headers::write_skip_slices`]): the forward reference of a P
//! picture is the last I or P picture decoded, which is the stream's last picture in display
//! order (H.262 §7.6.3.5; Annex C: an I or P picture is output when the next one is decoded).
//! So the repeats show the stream's last picture again, a frame period each, in the same
//! sequence and GOP: temporal_reference counts on in the GOP (§6.3.9), the field parity goes
//! on (§6.3.10: a frame picture's first field is the one after the last field shown).
//!
//! [`Tail`] reads the stream's headers as its access units go by and says whether repeats can
//! be made valid in it: frame pictures only, vbv_delay 0xFFFF throughout (a coded vbv_delay
//! would need values of its own in each repeat, Annex C.3.1), a sequence header seen.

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
    progressive_sequence: bool,
    seq: bool,
    field_pictures: bool,
    coded_vbv_delay: bool,
    /// The largest temporal_reference of the current GOP.
    max_tref: Option<u32>,
    last: Option<Shown>,
}

/// One picture's header fields, as [`Tail::push`] reads them.
#[derive(Clone, Copy, Debug, Default)]
struct Pic {
    tref: u32,
    vbv_delay: u32,
    ext: Option<(bool, bool, bool, u8)>,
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

impl Tail {
    /// An empty tail: nothing seen.
    pub fn new() -> Self {
        Self::default()
    }

    /// The next access unit of the stream in decoding order (its bytes, its presentation
    /// time in any unit the caller keeps).
    pub fn push(&mut self, data: &[u8], pts: i64) {
        let mut pic: Option<Pic> = None;
        let mut i = 0;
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
                    self.seq = true;
                }
                0xB5 if bits(b, 0, 4) == 1 => {
                    // sequence_extension: progressive_sequence after the profile and level
                    self.progressive_sequence = bits(b, 12, 1) == 1;
                }
                0xB5 if bits(b, 0, 4) == 8 => {
                    if let Some(p) = pic.as_mut() {
                        // f_codes (16), intra_dc_precision (2), then these
                        let structure = bits(b, 22, 2) as u8;
                        let tff = bits(b, 24, 1) == 1;
                        let rff = bits(b, 30, 1) == 1;
                        let prog = bits(b, 32, 1) == 1;
                        p.ext = Some((tff, rff, prog, structure));
                    }
                }
                0xB8 => self.max_tref = None,
                0x00 => {
                    pic = Some(Pic {
                        tref: bits(b, 0, 10),
                        vbv_delay: bits(b, 13, 16),
                        ext: None,
                    });
                }
                _ => {}
            }
            i += 4;
            if (0x01..=0xAF).contains(&code) {
                // slice data: nothing more of interest in this access unit
                break;
            }
        }
        let Some(p) = pic else { return };
        self.max_tref = Some(self.max_tref.map_or(p.tref, |m| m.max(p.tref)));
        if p.vbv_delay != 0xFFFF {
            self.coded_vbv_delay = true;
        }
        let (tff, rff, prog, structure) = p.ext.unwrap_or((true, false, true, 3));
        if structure != 3 {
            self.field_pictures = true;
        }
        if self.last.is_none_or(|l| pts > l.pts) {
            self.last = Some(Shown {
                pts,
                tff,
                rff,
                progressive_frame: prog,
            });
        }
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

    /// Whether repeats can be made in the stream ([`Tail::repeats`]).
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
        let mbw = self.width.div_ceil(16);
        let mbh = if self.progressive_sequence {
            self.height.div_ceil(16)
        } else {
            2 * self.height.div_ceil(32)
        };
        let mut top = self.next_top().unwrap_or(false);
        let tref0 = self.max_tref.map_or(0, |t| t + 1);
        let mut out = Vec::with_capacity(n);
        for (k, tref) in (0..n).zip(tref0..) {
            let three = k == 0 && first_three_fields;
            let mut au = Vec::new();
            {
                let mut b = BitWriter::new(&mut au);
                b.start(0x00); // picture_header (6.2.3)
                b.put(tref & 1023, 10); // temporal_reference
                b.put(u32::from(PicType::P.code()), 3);
                b.put(0xffff, 16); // vbv_delay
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
                b.put(u32::from(!self.progressive_sequence && top), 1);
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
            out.push(au);
            if three {
                top = !top;
            }
        }
        Ok(out)
    }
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
            f_code: 3,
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
