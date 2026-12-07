//! An MPEG-2 video decoder (ITU-T H.262 | ISO/IEC 13818-2), Main profile at Main and High
//! level as cable carries it, in safe Rust.
//!
//! The syntax is read by `tb-m2v-parse`, the parser the conformance verifier uses; this crate
//! reconstructs the samples:
//!
//! - inverse quantization with saturation and mismatch control (7.4);
//! - an integer IDCT with the accuracy of IEEE 1180, as Annex A requires ([`idct`]);
//! - every prediction of 7.6: frame and field prediction in frame pictures, field pictures
//!   with prediction from the first field of the same frame, 16x8, dual prime, half-sample
//!   interpolation, bidirectional averaging, the chroma vectors of 4:2:0, 4:2:2 and 4:4:4;
//! - the skipped macroblocks of 7.6.6;
//! - frame stores and the output reordering of 7.12 (reference frames held until the next
//!   one), with `top_field_first`, `repeat_first_field` and `progressive_frame` of each frame
//!   for display;
//! - concealment: a slice that cannot be decoded to its end stops there, the next slice
//!   goes on, and every macroblock left without data at the end of a picture is copied from
//!   the reference (or set to gray when there is none) and counted in [`Frame::concealed`];
//!   with [`Options::show_concealment`] its chroma is tinted so damage shows.
//!
//! It takes the elementary stream in pieces of any size ([`Decoder::push`], with the PTS of
//! the PES packet the piece came in) and gives frames in display order
//! ([`Decoder::next_frame`]). It never panics on any input and allocates only frame stores
//! (reused) and its input buffer.
//!
//! ```
//! use tb_m2v_decode::{Decoder, Options};
//! let mut d = Decoder::new(Options::default());
//! d.push(&[0, 0, 1, 0xB7], None);
//! d.flush();
//! assert!(d.next_frame().is_none());
//! ```
#![forbid(unsafe_code)]

pub mod idct;
mod mc;
mod recon;
pub mod y4m;

use std::collections::VecDeque;
use std::sync::Arc;

use tb_m2v_parse::headers::{
    GopHeader, PictureCodingExtension, PictureHeader, QuantMatrixExtension,
    SequenceDisplayExtension, SequenceExtension, SequenceHeader, default_intra_matrix, ext_id,
    extension_id, frame_rate,
};
use tb_m2v_parse::{B, FRAME, I, P, SliceParams, Tables, parse_slice};

use recon::{PicCtx, Recon};

/// Decoder settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Options {
    /// Tint the chroma of concealed macroblocks, so that damage shows.
    pub show_concealment: bool,
}

/// The three planes of a frame, at the coded size (whole macroblocks).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Planes {
    /// Luma, `width` x `height`, line after line.
    pub y: Vec<u8>,
    /// Cb, `cwidth` x `cheight`.
    pub cb: Vec<u8>,
    /// Cr, `cwidth` x `cheight`.
    pub cr: Vec<u8>,
    /// Coded luma width (the stride of `y`).
    pub width: usize,
    /// Coded luma height.
    pub height: usize,
    /// Chroma width (the stride of `cb` and `cr`).
    pub cwidth: usize,
    /// Chroma height.
    pub cheight: usize,
}

impl Planes {
    fn new(width: usize, height: usize, cwidth: usize, cheight: usize) -> Self {
        Self {
            y: vec![16; width * height],
            cb: vec![128; cwidth * cheight],
            cr: vec![128; cwidth * cheight],
            width,
            height,
            cwidth,
            cheight,
        }
    }

    /// Component `c` (0 Y, 1 Cb, 2 Cr): samples, stride, width, height.
    pub fn plane(&self, c: usize) -> (&[u8], usize, usize, usize) {
        match c {
            0 => (&self.y, self.width, self.width, self.height),
            1 => (&self.cb, self.cwidth, self.cwidth, self.cheight),
            _ => (&self.cr, self.cwidth, self.cwidth, self.cheight),
        }
    }

    fn plane_mut(&mut self, c: usize) -> (&mut [u8], usize, usize, usize) {
        match c {
            0 => (&mut self.y, self.width, self.width, self.height),
            1 => (&mut self.cb, self.cwidth, self.cwidth, self.cheight),
            _ => (&mut self.cr, self.cwidth, self.cwidth, self.cheight),
        }
    }
}

/// A decoded frame, in display order.
#[derive(Debug, Clone)]
pub struct Frame {
    /// The samples (shared with the decoder while the frame is a reference).
    pub planes: Arc<Planes>,
    /// horizontal_size: the displayed width (the planes may be wider).
    pub width: u32,
    /// vertical_size: the displayed height.
    pub height: u32,
    /// chroma_format: 1 4:2:0, 2 4:2:2, 3 4:4:4.
    pub chroma_format: u8,
    /// The PTS of the PES packet its first picture started in (90 kHz, as pushed).
    pub pts: Option<i64>,
    /// picture_coding_type of its (first) picture.
    pub picture_type: u8,
    /// The top field is displayed first. For a frame of two field pictures: the first one
    /// was the top field.
    pub top_field_first: bool,
    /// repeat_first_field: the frame lasts three fields (interlaced sequence) or two or three
    /// frame periods (progressive sequence, with `top_field_first`).
    pub repeat_first_field: bool,
    /// progressive_frame.
    pub progressive_frame: bool,
    /// progressive_sequence.
    pub progressive_sequence: bool,
    /// Frame rate (numerator, denominator), with the extension's factors.
    pub frame_rate: (u32, u32),
    /// aspect_ratio_information.
    pub aspect_ratio_information: u8,
    /// (colour_primaries, transfer_characteristics, matrix_coefficients) of the sequence
    /// display extension, if any.
    pub colour: Option<(u8, u8, u8)>,
    /// Macroblocks concealed (no data reached them).
    pub concealed: u32,
    /// temporal_reference of its (first) picture.
    pub temporal_reference: u16,
    /// The caption constructs its picture user data carried (ATSC A/53 Part 4 §6.2.3:
    /// `user_data_identifier` 'GA94', `user_data_type_code` 0x03, then `cc_data()`), three
    /// bytes each as CTA-708-E §4.3 Table 2 has them (`cc_valid` and `cc_type` in the low
    /// three bits of the first); a frame of two field pictures has the first field's, then the
    /// second's. Empty when it had none, or when `process_cc_data_flag` was 0 ("decoders
    /// shall discard", CTA-708-E §4.3). Decoded pictures give them in display order, as a
    /// caption decoder takes them (CTA-708-E §4.3.3 NOTE: cc_data() is reordered with its
    /// picture); a picture that is not decoded (skipped for a missing reference) gives none.
    pub cc_data: Vec<u8>,
}

/// Counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// Pictures (fields or frames) decoded.
    pub pictures: u64,
    /// Pictures skipped: no reference to predict from (the stream joined mid-GOP, a broken
    /// link, an open GOP's leading B-pictures), or no sequence header yet.
    pub skipped: u64,
    /// Frames given out.
    pub frames: u64,
    /// Problems of the syntax the slice parser found (each stops or damages a slice).
    pub syntax_errors: u64,
    /// Slices that could not be decoded to their end.
    pub slices_lost: u64,
    /// Macroblocks concealed.
    pub concealed: u64,
    /// Bytes pushed.
    pub bytes: u64,
}

#[derive(Debug, Clone)]
struct Sequence {
    hdr: SequenceHeader,
    ext: SequenceExtension,
    display: Option<SequenceDisplayExtension>,
    width: u32,
    height: u32,
    mb_w: u32,
    mb_h: u32,
}

impl Sequence {
    fn chroma(&self) -> u8 {
        self.ext.chroma_format.clamp(1, 3)
    }

    fn sizes(&self) -> (usize, usize, usize, usize) {
        let w = (self.mb_w * 16) as usize;
        let h = (self.mb_h * 16) as usize;
        match self.chroma() {
            1 => (w, h, w / 2, h / 2),
            2 => (w, h, w / 2, h),
            _ => (w, h, w, h),
        }
    }
}

/// The picture whose slices are being decoded.
#[derive(Debug, Clone)]
struct Pic {
    hdr: PictureHeader,
    ext: Option<PictureCodingExtension>,
    pts: Option<i64>,
    /// Decision taken at the first slice: decode (true) or skip.
    state: PicState,
    /// Its caption constructs ([`Frame::cc_data`]).
    cc: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PicState {
    Headers,
    Decoding,
    Skipping,
}

/// The frame being built from one frame picture or two field pictures.
#[derive(Debug)]
struct Building {
    planes: Arc<Planes>,
    /// The first field's parity (true: bottom) when the first picture was a field.
    first_field: Option<bool>,
    /// Both fields (or the frame) are there.
    complete: bool,
    ptype: u8,
    pts: Option<i64>,
    tff: bool,
    rff: bool,
    progressive_frame: bool,
    temporal_reference: u16,
    /// The caption constructs of its picture or pictures.
    cc: Vec<u8>,
    concealed: u32,
    /// Macroblocks of the current picture decoded.
    done: Vec<bool>,
}

/// The decoder.
#[derive(Debug)]
pub struct Decoder {
    opts: Options,
    tables: Tables,
    buf: Vec<u8>,
    /// Stream offset of `buf[0]`.
    buf_pos: u64,
    /// Where in `buf` to look for the next start code.
    scan: usize,
    /// PTS of pushed pieces: (first byte, end, pts).
    pts: VecDeque<(u64, u64, i64)>,
    seq: Option<Sequence>,
    pending_hdr: Option<SequenceHeader>,
    display: Option<SequenceDisplayExtension>,
    /// Weights in raster order: intra luma, non-intra luma, intra chroma, non-intra chroma.
    wq: [[u8; 64]; 4],
    closed_gop: bool,
    broken_link: bool,
    /// B-pictures are skipped until a reference picture follows the I-picture after a
    /// broken link.
    skip_b: bool,
    pic: Option<Pic>,
    building: Option<Building>,
    /// Copy of the first field, for the second field of a P frame.
    snapshot: Option<Arc<Planes>>,
    older: Option<Arc<Planes>>,
    newer: Option<Arc<Planes>>,
    /// The last reference frame, waiting to be displayed.
    held: Option<Frame>,
    out: VecDeque<Frame>,
    pool: Vec<Arc<Planes>>,
    stats: Stats,
}

/// Start code values.
const PICTURE: u8 = 0x00;
const SEQUENCE_HEADER: u8 = 0xB3;
const EXTENSION: u8 = 0xB5;
const SEQUENCE_END: u8 = 0xB7;
const GROUP: u8 = 0xB8;
const USER_DATA: u8 = 0xB2;

/// The `cc_data()` constructs of one picture user_data() (the bytes after its start code), if
/// it is ATSC caption data: A/53 Part 4 §6.2.3 Table 6.7, `user_data_identifier` 'GA94'
/// (0x47413934) and `user_data_type_code` 0x03 (Table 6.9), then `cc_data()` (CTA-708-E §4.3
/// Table 2: reserved, `process_cc_data_flag`, `zero_bit`, `cc_count` in one byte, a reserved
/// byte, `cc_count` constructs of three bytes). None for other user data, for
/// `process_cc_data_flag` 0, and for constructs cut short.
fn atsc_cc_data(ud: &[u8]) -> Option<&[u8]> {
    let (head, rest) = ud.split_at_checked(5)?;
    if head != [0x47, 0x41, 0x39, 0x34, 0x03] {
        return None;
    }
    let flags = *rest.first()?;
    if flags & 0x40 == 0 {
        return None;
    }
    let n = usize::from(flags & 0x1F);
    rest.get(2..2 + 3 * n)
}

/// The most input held while waiting for the end of a unit; a unit larger than this (no
/// start code in 4 MiB) is dropped.
const MAX_UNIT: usize = 4 << 20;

fn find_start(data: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    while i + 3 <= data.len() {
        match data.get(i + 2) {
            Some(&b) if b > 1 => i += 3,
            Some(&1) => {
                if data.get(i) == Some(&0) && data.get(i + 1) == Some(&0) {
                    return Some(i);
                }
                i += 3;
            }
            _ => i += 1,
        }
    }
    None
}

impl Decoder {
    /// A decoder at the start of a stream.
    pub fn new(opts: Options) -> Self {
        Self {
            opts,
            tables: Tables::new(),
            buf: Vec::new(),
            buf_pos: 0,
            scan: 0,
            pts: VecDeque::new(),
            seq: None,
            pending_hdr: None,
            display: None,
            wq: default_matrices(),
            closed_gop: false,
            broken_link: false,
            skip_b: false,
            pic: None,
            building: None,
            snapshot: None,
            older: None,
            newer: None,
            held: None,
            out: VecDeque::new(),
            pool: Vec::new(),
            stats: Stats::default(),
        }
    }

    /// Counters so far.
    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Takes the next frame in display order, if one is ready.
    pub fn next_frame(&mut self) -> Option<Frame> {
        self.out.pop_front()
    }

    /// Gives a frame's planes back for reuse (optional: a frame simply dropped is freed).
    pub fn recycle(&mut self, f: Frame) {
        if self.pool.len() < 8 {
            self.pool.push(f.planes);
        }
    }

    /// Pushes the next bytes of the elementary stream. `pts` is the PTS of the PES packet
    /// they are the start of (H.222.0 2.4.3.7: it belongs to the first picture that starts
    /// in that packet); None for a continuation or a packet without one.
    pub fn push(&mut self, data: &[u8], pts: Option<i64>) {
        let start = self.buf_pos + self.buf.len() as u64;
        self.stats.bytes += data.len() as u64;
        if let Some(p) = pts {
            self.pts.push_back((start, start + data.len() as u64, p));
            while self.pts.len() > 64 {
                self.pts.pop_front();
            }
        }
        self.buf.extend_from_slice(data);
        self.units(false);
    }

    /// The stream ends (or is cut): the data held is decoded, the picture finished and every
    /// frame given out.
    pub fn flush(&mut self) {
        self.units(true);
        self.finish_picture();
        self.complete_half_frame();
        if let Some(f) = self.held.take() {
            self.emit(f);
        }
    }

    /// Forgets the stream: held data, the picture in progress and the references (a channel
    /// change). Frames already given out stay out.
    pub fn reset(&mut self) {
        self.buf.clear();
        self.scan = 0;
        self.pts.clear();
        self.pic = None;
        self.building = None;
        self.snapshot = None;
        self.older = None;
        self.newer = None;
        self.held = None;
    }

    /// Data was lost before the bytes that follow: the unit in progress is dropped (its end
    /// is not the end the stream had), the picture in progress is finished with what it has.
    pub fn discontinuity(&mut self) {
        self.buf_pos += self.buf.len() as u64;
        self.buf.clear();
        self.scan = 0;
    }

    fn units(&mut self, end: bool) {
        loop {
            let Some(s) = find_start(&self.buf, 0) else {
                // no start code: keep the last two bytes (a start code may straddle)
                if self.buf.len() > 3 {
                    let drop = self.buf.len() - 3;
                    self.buf.drain(..drop);
                    self.buf_pos += drop as u64;
                }
                self.scan = 0;
                return;
            };
            if s > 0 {
                self.buf.drain(..s);
                self.buf_pos += s as u64;
                self.scan = 0;
            }
            let from = self.scan.max(4);
            match find_start(&self.buf, from) {
                Some(next) => {
                    let unit: Vec<u8> = self.buf.drain(..next).collect();
                    let at = self.buf_pos;
                    self.buf_pos += next as u64;
                    self.scan = 0;
                    self.unit(&unit, at);
                }
                None => {
                    if end && self.buf.len() >= 4 {
                        let unit = std::mem::take(&mut self.buf);
                        let at = self.buf_pos;
                        self.buf_pos += unit.len() as u64;
                        self.scan = 0;
                        self.unit(&unit, at);
                    } else if self.buf.len() > MAX_UNIT {
                        self.buf_pos += self.buf.len() as u64;
                        self.buf.clear();
                        self.scan = 0;
                    } else {
                        self.scan = self.buf.len().saturating_sub(3);
                    }
                    return;
                }
            }
        }
    }

    fn unit(&mut self, unit: &[u8], at: u64) {
        let Some(&code) = unit.get(3) else {
            return;
        };
        let payload = unit.get(4..).unwrap_or(&[]);
        match code {
            0x01..=0xAF => self.slice(code, payload),
            PICTURE => {
                self.finish_picture();
                let pts = self.pts_at(at);
                if let Some(hdr) = PictureHeader::read(payload) {
                    self.pic = Some(Pic {
                        hdr,
                        ext: None,
                        pts,
                        state: PicState::Headers,
                        cc: Vec::new(),
                    });
                }
            }
            SEQUENCE_HEADER => {
                self.finish_picture();
                self.pending_hdr = SequenceHeader::read(payload);
                if let Some(h) = &self.pending_hdr {
                    // all matrices go back to their defaults, then the loaded ones (6.3.11)
                    let mut wq = default_matrices();
                    if let Some(m) = h.intra_quantiser_matrix {
                        wq[0] = m;
                        wq[2] = m;
                    }
                    if let Some(m) = h.non_intra_quantiser_matrix {
                        wq[1] = m;
                        wq[3] = m;
                    }
                    self.wq = wq;
                }
            }
            EXTENSION => self.extension(payload),
            USER_DATA => {
                // picture user data: after the picture header, before its first slice
                if let Some(p) = self.pic.as_mut()
                    && p.state == PicState::Headers
                    && let Some(cc) = atsc_cc_data(payload)
                {
                    p.cc.extend_from_slice(cc);
                }
            }
            GROUP => {
                self.finish_picture();
                if let Some(g) = GopHeader::read(payload) {
                    self.closed_gop = g.closed_gop;
                    self.broken_link = g.broken_link;
                    if g.broken_link {
                        self.skip_b = true;
                    }
                }
            }
            SEQUENCE_END => {
                self.finish_picture();
                self.complete_half_frame();
                if let Some(f) = self.held.take() {
                    self.emit(f);
                }
            }
            _ => {}
        }
    }

    fn pts_at(&mut self, at: u64) -> Option<i64> {
        while let Some(&(s, e, p)) = self.pts.front() {
            if e <= at {
                self.pts.pop_front();
                continue;
            }
            if s <= at {
                self.pts.pop_front();
                return Some(p);
            }
            return None;
        }
        None
    }

    fn extension(&mut self, payload: &[u8]) {
        match extension_id(payload) {
            Some(ext_id::SEQUENCE) => {
                let Some(hdr) = self.pending_hdr.take() else {
                    return;
                };
                let Some(ext) = SequenceExtension::read(payload) else {
                    return;
                };
                let width = hdr.horizontal_size_value | (ext.horizontal_size_extension << 12);
                let height = hdr.vertical_size_value | (ext.vertical_size_extension << 12);
                if width == 0 || height == 0 || width > 4096 || height > 4096 {
                    self.seq = None;
                    return;
                }
                let mb_w = width.div_ceil(16);
                let mb_h = if ext.progressive_sequence {
                    height.div_ceil(16)
                } else {
                    2 * height.div_ceil(32)
                };
                let display = self
                    .seq
                    .as_ref()
                    .filter(|s| s.width == width && s.height == height)
                    .and(self.display);
                self.seq = Some(Sequence {
                    hdr,
                    ext,
                    display,
                    width,
                    height,
                    mb_w,
                    mb_h,
                });
            }
            Some(ext_id::SEQUENCE_DISPLAY) => {
                self.display = SequenceDisplayExtension::read(payload);
                if let Some(s) = self.seq.as_mut() {
                    s.display = self.display;
                }
            }
            Some(ext_id::QUANT_MATRIX) => {
                if let Some(q) = QuantMatrixExtension::read(payload) {
                    // a luma matrix is loaded into the chroma matrix too (6.3.11)
                    if let Some(m) = q.intra {
                        self.wq[0] = m;
                        self.wq[2] = m;
                    }
                    if let Some(m) = q.non_intra {
                        self.wq[1] = m;
                        self.wq[3] = m;
                    }
                    if let Some(m) = q.chroma_intra {
                        self.wq[2] = m;
                    }
                    if let Some(m) = q.chroma_non_intra {
                        self.wq[3] = m;
                    }
                }
            }
            Some(ext_id::PICTURE_CODING) => {
                if let Some(p) = self.pic.as_mut()
                    && p.ext.is_none()
                {
                    p.ext = PictureCodingExtension::read(payload);
                }
            }
            _ => {}
        }
    }

    fn alloc(&mut self, seq: &Sequence) -> Arc<Planes> {
        let (w, h, cw, ch) = seq.sizes();
        if let Some(i) = self.pool.iter().position(|p| {
            Arc::strong_count(p) == 1
                && p.width == w
                && p.height == h
                && p.cwidth == cw
                && p.cheight == ch
        }) {
            return self.pool.swap_remove(i);
        }
        self.pool
            .retain(|p| Arc::strong_count(p) > 1 || p.width == w);
        Arc::new(Planes::new(w, h, cw, ch))
    }

    /// Decides at the first slice whether the picture is decoded, and sets up its frame.
    fn begin_picture(&mut self) -> bool {
        let Some(seq) = self.seq.clone() else {
            return false;
        };
        let Some(pic) = self.pic.clone() else {
            return false;
        };
        let Some(ext) = pic.ext else {
            return false;
        };
        let ptype = pic.hdr.picture_coding_type;
        if !(I..=B).contains(&ptype) || ext.picture_structure == 0 {
            return false;
        }
        let field = ext.picture_structure != FRAME;
        let bottom = ext.picture_structure == 2;
        // the second field of the frame being built?
        let second = field
            && self.building.as_ref().is_some_and(|b| {
                !b.complete
                    && b.first_field == Some(!bottom)
                    && ((b.ptype == B) == (ptype == B))
                    && b.planes.width == (seq.mb_w * 16) as usize
            });
        if !second {
            self.complete_half_frame();
            // references this picture needs (7.6.2)
            let ok = match ptype {
                I => true,
                P => self.newer.is_some(),
                _ => {
                    self.newer.is_some()
                        && (self.older.is_some() || self.closed_gop)
                        && !self.skip_b
                }
            };
            if !ok {
                return false;
            }
            if ptype != B {
                // the reference after the I-picture of a broken link: B-pictures decode
                // again after it
                if ptype == P {
                    self.skip_b = false;
                }
            }
            let planes = self.alloc(&seq);
            let mb_count = (seq.mb_w * seq.mb_h) as usize;
            self.building = Some(Building {
                planes,
                first_field: field.then_some(bottom),
                complete: false,
                ptype,
                pts: pic.pts,
                tff: if field { !bottom } else { ext.top_field_first },
                rff: !field && ext.repeat_first_field,
                progressive_frame: ext.progressive_frame,
                temporal_reference: pic.hdr.temporal_reference,
                cc: pic.cc.clone(),
                concealed: 0,
                done: vec![false; mb_count],
            });
            self.snapshot = None;
        } else if let Some(b) = self.building.as_mut() {
            // a copy of the first field for the second field of a P frame to predict from
            self.snapshot = (ptype == P).then(|| Arc::new((*b.planes).clone()));
            b.done.fill(false);
            b.cc.extend_from_slice(&pic.cc);
        }
        true
    }

    fn slice(&mut self, code: u8, payload: &[u8]) {
        let state = match self.pic.as_ref() {
            Some(p) => p.state,
            None => return,
        };
        let state = if state == PicState::Headers {
            let s = if self.begin_picture() {
                PicState::Decoding
            } else {
                self.stats.skipped += 1;
                PicState::Skipping
            };
            if let Some(p) = self.pic.as_mut() {
                p.state = s;
            }
            s
        } else {
            state
        };
        if state != PicState::Decoding {
            return;
        }
        let (Some(seq), Some(pic)) = (self.seq.as_ref(), self.pic.as_ref()) else {
            return;
        };
        let Some(ext) = pic.ext else {
            return;
        };
        let Some(b) = self.building.as_mut() else {
            return;
        };
        let ptype = pic.hdr.picture_coding_type;
        let frame_pic = ext.picture_structure == FRAME;
        let sp = SliceParams {
            ptype,
            structure: ext.picture_structure,
            f_code: ext.f_code,
            dc_prec: ext.intra_dc_precision,
            fpfd: ext.frame_pred_frame_dct,
            cmv: ext.concealment_motion_vectors,
            q_scale_type: ext.q_scale_type,
            intra_vlc: ext.intra_vlc_format,
            chroma: seq.chroma(),
            mb_w: seq.mb_w,
            mb_h: if frame_pic { seq.mb_h } else { seq.mb_h / 2 },
            vsize_gt_2800: seq.height > 2800,
        };
        let scan = &self.tables.scan_pos[usize::from(ext.alternate_scan)];
        let (fwd, bwd) = if ptype == B {
            (
                self.older.as_deref().or(self.newer.as_deref()),
                self.newer.as_deref(),
            )
        } else {
            (self.newer.as_deref(), None)
        };
        let ctx = PicCtx {
            ptype,
            structure: ext.picture_structure,
            tff: ext.top_field_first,
            chroma: seq.chroma(),
            mb_w: seq.mb_w,
            intra_dc_mult: 8 >> ext.intra_dc_precision.min(3),
            scan,
            wq: &self.wq,
            fwd,
            bwd,
            first_field: self.snapshot.as_deref(),
        };
        let Some(planes) = Arc::get_mut(&mut b.planes) else {
            return;
        };
        let mut r = Recon::new(&ctx, planes, &mut b.done);
        let lost = parse_slice(&self.tables, &sp, &mut r, u32::from(code), payload).is_err();
        self.stats.syntax_errors += r.problems;
        if lost {
            self.stats.slices_lost += 1;
        }
    }

    /// The picture's slices are over: conceals what no slice reached; a frame is complete
    /// when it was a frame picture or a second field.
    fn finish_picture(&mut self) {
        let Some(pic) = self.pic.take() else {
            return;
        };
        if pic.state != PicState::Decoding {
            return;
        }
        let Some(ext) = pic.ext else {
            return;
        };
        self.stats.pictures += 1;
        let ptype = pic.hdr.picture_coding_type;
        let structure = ext.picture_structure;
        let Some(seq) = self.seq.clone() else {
            return;
        };
        let _ = ptype;
        let reference = self.newer.clone();
        let show = self.opts.show_concealment;
        let Some(b) = self.building.as_mut() else {
            return;
        };
        let missing = conceal(b, &seq, structure, reference.as_deref(), show);
        b.concealed += missing;
        self.stats.concealed += u64::from(missing);
        if structure == FRAME || b.first_field != Some(structure == 2) {
            b.complete = true;
            self.complete_frame();
        }
    }

    /// A first field whose second field never came: the frame is completed from it (its
    /// lines repeated) and counted as concealed.
    fn complete_half_frame(&mut self) {
        let Some(b) = self.building.as_mut() else {
            return;
        };
        if b.complete {
            return;
        }
        let Some(bottom) = b.first_field else {
            return;
        };
        let Some(planes) = Arc::get_mut(&mut b.planes) else {
            return;
        };
        for c in 0..3 {
            let (data, stride, _, h) = planes.plane_mut(c);
            for line in 0..h / 2 {
                let (src, dst) = if bottom {
                    (2 * line + 1, 2 * line)
                } else {
                    (2 * line, 2 * line + 1)
                };
                if src < h && dst < h {
                    data.copy_within(src * stride..(src + 1) * stride, dst * stride);
                }
            }
        }
        let half = (b.done.len() / 2) as u32;
        b.concealed += half;
        self.stats.concealed += u64::from(half);
        b.complete = true;
        self.complete_frame();
    }

    fn complete_frame(&mut self) {
        let Some(b) = self.building.take() else {
            return;
        };
        let Some(seq) = self.seq.as_ref() else {
            return;
        };
        self.snapshot = None;
        let (n, d) = frame_rate(seq.hdr.frame_rate_code).unwrap_or((30000, 1001));
        let frame = Frame {
            planes: b.planes.clone(),
            width: seq.width,
            height: seq.height,
            chroma_format: seq.chroma(),
            pts: b.pts,
            picture_type: b.ptype,
            top_field_first: b.tff,
            repeat_first_field: b.rff,
            progressive_frame: b.progressive_frame,
            progressive_sequence: seq.ext.progressive_sequence,
            frame_rate: (
                n * (seq.ext.frame_rate_extension_n + 1),
                d * (seq.ext.frame_rate_extension_d + 1),
            ),
            aspect_ratio_information: seq.hdr.aspect_ratio_information,
            colour: seq.display.and_then(|d| d.colour),
            concealed: b.concealed,
            temporal_reference: b.temporal_reference,
            cc_data: b.cc,
        };
        let low_delay = seq.ext.low_delay;
        if b.ptype == B {
            self.emit(frame);
        } else {
            if let Some(old) = self.older.take()
                && self.pool.len() < 8
            {
                self.pool.push(old);
            }
            self.older = self.newer.take();
            self.newer = Some(b.planes);
            if low_delay {
                self.emit(frame);
            } else if let Some(prev) = self.held.replace(frame) {
                self.emit(prev);
            }
        }
    }

    fn emit(&mut self, f: Frame) {
        self.stats.frames += 1;
        self.out.push_back(f);
    }
}

fn default_matrices() -> [[u8; 64]; 4] {
    let intra = default_intra_matrix();
    [intra, [16; 64], intra, [16; 64]]
}

/// Conceals the macroblocks of the picture just decoded that no slice reached: a copy of the
/// same place in the reference (the same field for a field picture), or gray. Returns their
/// number.
fn conceal(
    b: &mut Building,
    seq: &Sequence,
    structure: u8,
    reference: Option<&Planes>,
    show: bool,
) -> u32 {
    let field = structure != FRAME;
    let mb_h = if field { seq.mb_h / 2 } else { seq.mb_h };
    let n = (seq.mb_w * mb_h) as usize;
    let missing: Vec<u32> = (0..n as u32)
        .filter(|&a| !b.done.get(a as usize).copied().unwrap_or(false))
        .collect();
    if missing.is_empty() {
        return 0;
    }
    let Some(planes) = Arc::get_mut(&mut b.planes) else {
        return missing.len() as u32;
    };
    let (sx, sy) = match seq.chroma() {
        1 => (1, 1),
        2 => (1, 0),
        _ => (0, 0),
    };
    for &a in &missing {
        let (col, row) = ((a % seq.mb_w) as usize, (a / seq.mb_w) as usize);
        for c in 0..3 {
            let (mw, mh) = if c == 0 {
                (16, 16)
            } else {
                (16 >> sx, 16 >> sy)
            };
            let (data, stride, _, _) = planes.plane_mut(c);
            let src = reference.map(|r| r.plane(c).0);
            for yy in 0..mh {
                let line = if field {
                    2 * (row * mh + yy) + usize::from(structure == 2)
                } else {
                    row * mh + yy
                };
                let o = line * stride + col * mw;
                let Some(d) = data.get_mut(o..o + mw) else {
                    continue;
                };
                match src.and_then(|s| s.get(o..o + mw)) {
                    Some(s) if !(show && c != 0) => d.copy_from_slice(s),
                    _ if show && c != 0 => d.fill(if c == 1 { 200 } else { 220 }),
                    _ => d.fill(128),
                }
            }
        }
    }
    missing.len() as u32
}
