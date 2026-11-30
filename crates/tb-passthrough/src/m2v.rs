//! MPEG-2 video for the gate: start codes into access units, the header facts the gate needs,
//! and decoding and presentation times on the program's grid (H.262 Annex C).
//!
//! An access unit is a coded picture with the headers before it (sequence header and
//! extensions, GOP header, user data) and, for the last picture of a sequence, the
//! sequence_end_code after it (H.222.0 §2.1.1). A new access unit starts at a sequence header,
//! a GOP header or a picture header once the current one has a picture.
//!
//! The bytes are never changed: the gate releases them as they came.

/// A bit reader that returns zeros past the end and says so.
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    over: bool,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            over: false,
        }
    }

    fn read(&mut self, n: u32) -> u32 {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = self.data.get(self.pos / 8).copied();
            let bit = match byte {
                Some(b) => (b >> (7 - (self.pos % 8))) & 1,
                None => {
                    self.over = true;
                    0
                }
            };
            v = (v << 1) | u32::from(bit);
            self.pos += 1;
        }
        v
    }

    fn bit(&mut self) -> bool {
        self.read(1) == 1
    }
}

/// The start code values the splitter cares about (H.262 Table 6-1).
pub(crate) const PICTURE: u8 = 0x00;
pub(crate) const SEQUENCE_HEADER: u8 = 0xB3;
pub(crate) const EXTENSION: u8 = 0xB5;
pub(crate) const SEQUENCE_END: u8 = 0xB7;
pub(crate) const GOP: u8 = 0xB8;
pub(crate) const USER_DATA: u8 = 0xB2;

/// picture_coding_type values.
pub(crate) const I: u8 = 1;
pub(crate) const B: u8 = 3;

/// The next start code prefix at or after `from`.
fn next_start_code(data: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    while i + 2 < data.len() {
        match data.get(i + 2).copied() {
            Some(b) if b > 1 => i += 3,
            Some(1) if data.get(i) == Some(&0) && data.get(i + 1) == Some(&0) => return Some(i),
            _ => i += 1,
        }
    }
    None
}

/// Cuts a byte stream into access units, bounded: an access unit larger than `limit` is cut
/// there (and marked).
#[derive(Debug, Clone)]
pub(crate) struct Splitter {
    buf: Vec<u8>,
    /// Where to look for the next start code.
    scan: usize,
    /// The access unit in `buf` has a picture header.
    has_pic: bool,
    /// Bytes before the first start code were dropped.
    pub(crate) dropped: u64,
    synced: bool,
    limit: usize,
}

/// A cut access unit: its bytes, and whether it was cut by the size limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cut {
    pub(crate) bytes: Vec<u8>,
    pub(crate) oversize: bool,
}

impl Splitter {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            buf: Vec::new(),
            scan: 0,
            has_pic: false,
            dropped: 0,
            synced: false,
            limit: limit.max(16),
        }
    }

    /// Adds bytes; returns the access units completed by them.
    pub(crate) fn push(&mut self, data: &[u8]) -> Vec<Cut> {
        let mut out = Vec::new();
        let mut data = data;
        while !data.is_empty() {
            let room = self
                .limit
                .saturating_add(4)
                .saturating_sub(self.buf.len())
                .max(4);
            let take = room.min(data.len());
            self.buf.extend_from_slice(data.get(..take).unwrap_or(&[]));
            data = data.get(take..).unwrap_or(&[]);
            self.drain(&mut out);
            if self.buf.len() > self.limit {
                // no boundary within the limit: cut here
                out.push(Cut {
                    bytes: std::mem::take(&mut self.buf),
                    oversize: true,
                });
                self.scan = 0;
                self.has_pic = false;
                self.synced = false;
            }
        }
        out
    }

    fn drain(&mut self, out: &mut Vec<Cut>) {
        if !self.synced {
            match next_start_code(&self.buf, 0) {
                Some(0) => self.synced = true,
                Some(i) => {
                    self.dropped += i as u64;
                    self.buf.drain(..i);
                    self.synced = true;
                }
                None => {
                    // keep the last two bytes: they may begin a start code
                    let keep = self.buf.len().min(2);
                    let cut = self.buf.len() - keep;
                    self.dropped += cut as u64;
                    self.buf.drain(..cut);
                    return;
                }
            }
            self.scan = 0;
            self.has_pic = false;
        }
        loop {
            let Some(s) = next_start_code(&self.buf, self.scan) else {
                self.scan = self.buf.len().saturating_sub(2);
                return;
            };
            let Some(&code) = self.buf.get(s + 3) else {
                self.scan = s;
                return;
            };
            self.scan = s + 3;
            let starts = matches!(code, SEQUENCE_HEADER | GOP | PICTURE);
            if starts && self.has_pic && s > 0 {
                let rest = self.buf.split_off(s);
                let bytes = std::mem::replace(&mut self.buf, rest);
                out.push(Cut {
                    bytes,
                    oversize: false,
                });
                self.scan = 3;
                self.has_pic = false;
            }
            if code == PICTURE {
                self.has_pic = true;
            }
        }
    }

    /// The end of the input: what is left is the last access unit, if it has a picture.
    pub(crate) fn finish(&mut self) -> Option<Cut> {
        let bytes = std::mem::take(&mut self.buf);
        let had = std::mem::replace(&mut self.has_pic, false);
        self.scan = 0;
        self.synced = false;
        (had && !bytes.is_empty()).then_some(Cut {
            bytes,
            oversize: false,
        })
    }

    /// Discards what is buffered (lost input).
    pub(crate) fn reset(&mut self) {
        // what is thrown away counts as dropped: the caller finds each access unit's packet
        // by its offset in the stream
        self.dropped += self.buf.len() as u64;
        self.buf.clear();
        self.scan = 0;
        self.has_pic = false;
        self.synced = false;
    }
}

/// The sequence header and sequence extension (H.262 §6.2.2.1, §6.2.2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SeqInfo {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) aspect: u8,
    pub(crate) frame_rate_code: u8,
    pub(crate) frame_rate_ext: (u8, u8),
    /// bit_rate in bit/s (units of 400).
    pub(crate) bit_rate: u64,
    /// vbv_buffer_size in bits (units of 16 384).
    pub(crate) vbv_bits: u64,
    pub(crate) profile_level: u8,
    pub(crate) progressive: bool,
    pub(crate) chroma: u8,
    pub(crate) low_delay: bool,
    /// A sequence extension followed (MPEG-2, not MPEG-1).
    pub(crate) has_ext: bool,
}

impl SeqInfo {
    /// Frames per second, reduced, from frame_rate_code and the extension (Table 6-4).
    pub(crate) fn frame_rate(&self) -> Option<(u64, u64)> {
        let (n, d): (u64, u64) = match self.frame_rate_code {
            1 => (24_000, 1_001),
            2 => (24, 1),
            3 => (25, 1),
            4 => (30_000, 1_001),
            5 => (30, 1),
            6 => (50, 1),
            7 => (60_000, 1_001),
            8 => (60, 1),
            _ => return None,
        };
        let n = n * (u64::from(self.frame_rate_ext.0) + 1);
        let d = d * (u64::from(self.frame_rate_ext.1) + 1);
        let g = gcd(n, d);
        Some((n / g, d / g))
    }
}

/// The frame_rate_code of a frame rate of H.262 Table 6-4 (without frame_rate_extension).
pub(crate) fn frame_rate_code(n: u32, d: u32) -> Option<u8> {
    let g = gcd(u64::from(n), u64::from(d));
    Some(match (u64::from(n) / g, u64::from(d) / g) {
        (24_000, 1_001) => 1,
        (24, 1) => 2,
        (25, 1) => 3,
        (30_000, 1_001) => 4,
        (30, 1) => 5,
        (50, 1) => 6,
        (60_000, 1_001) => 7,
        (60, 1) => 8,
        _ => return None,
    })
}

/// Rmax, bit/s, of a profile_and_level_indication of Main or Simple profile (H.262 §8,
/// Tables 8-2, 8-3 and 8-13): Low 4, Main 15, High-1440 60, High 80 Mbit/s. `None` for the
/// escape bit, another profile or a reserved level (the verifier refuses those).
pub(crate) fn rmax(profile_and_level: u8) -> Option<u64> {
    let profile = (profile_and_level >> 4) & 7;
    if profile_and_level & 0x80 != 0 || !matches!(profile, 4 | 5) {
        return None;
    }
    let mbps = match (profile, profile_and_level & 0x0F) {
        (4, 0b1010) => 4,
        (_, 0b1000) => 15,
        (4, 0b0110) => 60,
        (4, 0b0100) => 80,
        _ => return None,
    };
    Some(mbps * 1_000_000)
}

pub(crate) fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a.max(1)
}

/// The picture header and picture coding extension (§6.2.3, §6.2.3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PicInfo {
    pub(crate) ptype: u8,
    pub(crate) tr: u16,
    pub(crate) vbv_delay: u16,
    /// picture_structure: 3 is a frame picture.
    pub(crate) structure: u8,
    pub(crate) tff: bool,
    pub(crate) rff: bool,
}

/// The caption user data of an access unit, by form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Captions {
    /// ATSC captions: user_data_identifier 'GA94' with user_data_type_code 0x03 (A/53-4
    /// §6.2.3, Tables 6.7 to 6.9).
    pub(crate) a53: bool,
    /// DVD-Video line 21 captions: 'CC' 0x01 0xF8, after the GOP header. No ATSC or SCTE
    /// standard defines it; receivers discard it (A/53-4 §6.2.2).
    pub(crate) dvd: bool,
    /// SCTE 20 captions: user_data_type_code 0x03 with no identifier. The next byte is
    /// '1000 000x' as `tb-m2v-verify` reads it, or 'x000 0001' as decoders do (SCTE 20 is
    /// not among the documents held here); either counts.
    pub(crate) scte20: bool,
}

impl Captions {
    fn of(payload: &[u8]) -> Captions {
        match payload {
            [b'G', b'A', b'9', b'4', 0x03, ..] => Captions {
                a53: true,
                ..Captions::default()
            },
            [b'C', b'C', 0x01, 0xF8, ..] => Captions {
                dvd: true,
                ..Captions::default()
            },
            [0x03, b, ..] if b & 0xFE == 0x80 || b & 0x7F == 0x01 => Captions {
                scte20: true,
                ..Captions::default()
            },
            _ => Captions::default(),
        }
    }

    pub(crate) fn add(&mut self, o: Captions) {
        self.a53 |= o.a53;
        self.dvd |= o.dvd;
        self.scte20 |= o.scte20;
    }
}

/// What the gate knows of one access unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct AuInfo {
    pub(crate) seq: Option<SeqInfo>,
    /// (closed_gop, broken_link) of a GOP header in the access unit.
    pub(crate) gop: Option<(bool, bool)>,
    pub(crate) pic: Option<PicInfo>,
    pub(crate) seq_end: bool,
    /// Caption user data, anywhere in the access unit.
    pub(crate) captions: Captions,
    /// progressive_sequence of the sequence the access unit belongs to, as the front last
    /// saw it (H.262 §6.3.10: repeat_first_field means three fields in an interlaced
    /// sequence, two or three frames in a progressive one).
    pub(crate) progressive: Option<bool>,
    /// A header was cut short.
    pub(crate) truncated: bool,
}

/// Reads the headers of an access unit.
pub(crate) fn parse(au: &[u8]) -> AuInfo {
    let mut info = AuInfo::default();
    let mut cur = next_start_code(au, 0);
    let mut pending_seq: Option<SeqInfo> = None;
    let mut pic: Option<PicInfo> = None;
    while let Some(s) = cur {
        let next = next_start_code(au, s + 3);
        let end = next.unwrap_or(au.len());
        let Some(&code) = au.get(s + 3) else {
            info.truncated = true;
            break;
        };
        let payload = au.get(s + 4..end).unwrap_or(&[]);
        let mut r = Bits::new(payload);
        match code {
            SEQUENCE_HEADER => {
                let width = r.read(12);
                let height = r.read(12);
                let aspect = r.read(4) as u8;
                let frc = r.read(4) as u8;
                let br = r.read(18);
                r.read(1);
                let vbv = r.read(10);
                pending_seq = Some(SeqInfo {
                    width,
                    height,
                    aspect,
                    frame_rate_code: frc,
                    frame_rate_ext: (0, 0),
                    bit_rate: u64::from(br) * 400,
                    vbv_bits: u64::from(vbv) * 16_384,
                    profile_level: 0,
                    progressive: true,
                    chroma: 1,
                    low_delay: false,
                    has_ext: false,
                });
                info.truncated |= r.over;
            }
            EXTENSION => match r.read(4) {
                1 => {
                    if let Some(sq) = pending_seq.as_mut() {
                        sq.profile_level = r.read(8) as u8;
                        sq.progressive = r.bit();
                        sq.chroma = r.read(2) as u8;
                        sq.width |= r.read(2) << 12;
                        sq.height |= r.read(2) << 12;
                        let brx = r.read(12);
                        r.read(1);
                        let vbvx = r.read(8);
                        sq.low_delay = r.bit();
                        let n = r.read(2) as u8;
                        let d = r.read(5) as u8;
                        sq.frame_rate_ext = (n, d);
                        sq.bit_rate += (u64::from(brx) << 18) * 400;
                        sq.vbv_bits += (u64::from(vbvx) << 10) * 16_384;
                        sq.has_ext = true;
                        info.truncated |= r.over;
                    }
                }
                8 => {
                    if let Some(p) = pic.as_mut() {
                        r.read(16); // f_codes
                        r.read(2); // intra_dc_precision
                        p.structure = r.read(2) as u8;
                        p.tff = r.bit();
                        r.read(5); // fpfd, cmv, q_scale_type, intra_vlc, alternate_scan
                        p.rff = r.bit();
                        info.truncated |= r.over;
                    }
                }
                _ => {}
            },
            GOP => {
                r.read(25);
                let closed = r.bit();
                let broken = r.bit();
                info.gop = Some((closed, broken));
                info.truncated |= r.over;
            }
            PICTURE => {
                if pic.is_some() {
                    // a second picture: the splitter does not make these
                    info.truncated = true;
                    break;
                }
                let tr = r.read(10) as u16;
                let ptype = r.read(3) as u8;
                let vbv_delay = r.read(16) as u16;
                pic = Some(PicInfo {
                    ptype,
                    tr,
                    vbv_delay,
                    structure: 3,
                    tff: false,
                    rff: false,
                });
                info.truncated |= r.over;
            }
            SEQUENCE_END => info.seq_end = true,
            USER_DATA => info.captions.add(Captions::of(payload)),
            _ => {}
        }
        cur = next;
    }
    info.seq = pending_seq;
    info.pic = pic;
    info
}

/// The display duration of a frame picture in field periods (half frame periods for a
/// progressive sequence): H.262 §6.3.10 and Table 6-18 (repeat_first_field).
pub(crate) fn fields(p: &PicInfo, progressive_sequence: bool) -> i64 {
    match (progressive_sequence, p.rff, p.tff) {
        (true, false, _) => 2,
        (true, true, false) => 4,
        (true, true, true) => 6,
        (false, false, _) => 2,
        (false, true, _) => 3,
    }
}

/// Decoding and presentation times of the frame pictures of a run, in field periods from the
/// run's start, by H.262 Annex C: the decoding interval after a B picture (or any picture of
/// a low-delay sequence) is its own display duration, after an I or P picture the display
/// duration of the previous I or P picture (C.9 to C.12). Presentation is continuous in
/// display order across groups (§6.1.1.11).
#[derive(Debug, Clone)]
pub(crate) struct Clock {
    progressive: bool,
    low_delay: bool,
    d_next: i64,
    p_next: i64,
    prev_anchor: Option<i64>,
    /// Fields from decoding to presentation for B pictures; fixed at the run's first group.
    pub(crate) delay: Option<i64>,
}

/// Why a group cannot be stamped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClockError {
    /// Two pictures of the group have the same temporal_reference.
    DuplicateTr(u16),
    /// A B picture would be presented at another time than it is decoded.
    BNotAtDecode { index: usize, off: i64 },
    /// A picture would be presented before it is decoded; it needs this delay.
    NeedsDelay { index: usize, needed: i64 },
}

/// One stamp: decoding and presentation time in field periods, and the display duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub(crate) dts: i64,
    pub(crate) pts: i64,
    pub(crate) fields: i64,
}

impl Clock {
    pub(crate) fn new(progressive: bool, low_delay: bool) -> Self {
        Self {
            progressive,
            low_delay,
            d_next: 0,
            p_next: 0,
            prev_anchor: None,
            delay: None,
        }
    }

    /// The decoding time of the next group's first picture, fields from the run's start.
    pub(crate) fn next_dts(&self) -> i64 {
        self.d_next
    }

    /// Stamps a group's pictures in coded order. On error the clock is unchanged.
    pub(crate) fn stamp(&mut self, pics: &[PicInfo]) -> Result<Vec<Stamp>, ClockError> {
        let mut d = self.d_next;
        let mut prev_anchor = self.prev_anchor;
        let mut dts = Vec::with_capacity(pics.len());
        let mut durs = Vec::with_capacity(pics.len());
        for p in pics {
            let own = fields(p, self.progressive);
            dts.push(d);
            durs.push(own);
            let b = p.ptype == B || self.low_delay;
            let dt = if b { own } else { prev_anchor.unwrap_or(2) };
            if p.ptype != B {
                prev_anchor = Some(own);
            }
            d += dt;
        }
        // display order: by temporal_reference within the group
        let mut order: Vec<usize> = (0..pics.len()).collect();
        order.sort_by_key(|&i| pics.get(i).map_or(0, |p| p.tr));
        for w in order.windows(2) {
            if let [a, b] = w {
                let (ta, tb) = (pics.get(*a).map(|p| p.tr), pics.get(*b).map(|p| p.tr));
                if ta == tb {
                    return Err(ClockError::DuplicateTr(ta.unwrap_or(0)));
                }
            }
        }
        let mut pts = vec![0i64; pics.len()];
        let mut p = self.p_next;
        for &i in &order {
            if let Some(slot) = pts.get_mut(i) {
                *slot = p;
            }
            p += durs.get(i).copied().unwrap_or(2);
        }
        let delay = match self.delay {
            Some(v) => v,
            None => {
                let bs: Vec<i64> = pics
                    .iter()
                    .enumerate()
                    .filter(|(_, q)| q.ptype == B && !self.low_delay)
                    .map(|(i, _)| {
                        dts.get(i).copied().unwrap_or(0) - pts.get(i).copied().unwrap_or(0)
                    })
                    .collect();
                match bs.first() {
                    Some(&v) => v,
                    None => (0..pics.len())
                        .map(|i| {
                            dts.get(i).copied().unwrap_or(0) - pts.get(i).copied().unwrap_or(0)
                        })
                        .max()
                        .unwrap_or(0)
                        .max(0),
                }
            }
        };
        for (i, q) in pics.iter().enumerate() {
            let di = dts.get(i).copied().unwrap_or(0);
            let pi = pts.get(i).copied().unwrap_or(0) + delay;
            if q.ptype == B && !self.low_delay && pi != di {
                return Err(ClockError::BNotAtDecode {
                    index: i,
                    off: pi - di,
                });
            }
            if pi < di {
                return Err(ClockError::NeedsDelay {
                    index: i,
                    needed: di - pts.get(i).copied().unwrap_or(0),
                });
            }
        }
        let out = (0..pics.len())
            .map(|i| Stamp {
                dts: dts.get(i).copied().unwrap_or(0),
                pts: pts.get(i).copied().unwrap_or(0) + delay,
                fields: durs.get(i).copied().unwrap_or(2),
            })
            .collect();
        self.d_next = d;
        self.p_next = p;
        self.prev_anchor = prev_anchor;
        self.delay = Some(delay);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pic(ptype: u8, tr: u16) -> PicInfo {
        PicInfo {
            ptype,
            tr,
            vbv_delay: 0xFFFF,
            structure: 3,
            tff: false,
            rff: false,
        }
    }

    #[test]
    fn ibbp_is_stamped_as_annex_c_says() {
        let mut c = Clock::new(true, false);
        // coded I0 P3 B1 B2
        let s = c
            .stamp(&[pic(I, 0), pic(2, 3), pic(B, 1), pic(B, 2)])
            .unwrap();
        let d: Vec<(i64, i64)> = s.iter().map(|x| (x.dts, x.pts)).collect();
        assert_eq!(d, [(0, 2), (2, 8), (4, 4), (6, 6)]);
        // the next group continues both lines
        let s = c.stamp(&[pic(I, 0), pic(2, 1)]).unwrap();
        assert_eq!((s[0].dts, s[0].pts), (8, 10));
    }

    #[test]
    fn ippp_and_leading_b() {
        let mut c = Clock::new(true, false);
        let s = c.stamp(&[pic(I, 0), pic(2, 1), pic(2, 2)]).unwrap();
        assert!(s.iter().all(|x| x.dts == x.pts));
        let mut c = Clock::new(true, false);
        // closed GOP with leading B pictures: I2 B0 B1 P5 B3 B4
        let s = c
            .stamp(&[
                pic(I, 2),
                pic(B, 0),
                pic(B, 1),
                pic(2, 5),
                pic(B, 3),
                pic(B, 4),
            ])
            .unwrap();
        assert!(s.iter().all(|x| x.pts >= x.dts));
        assert_eq!(s[1].pts, s[1].dts);
        assert!(c.stamp(&[pic(I, 0), pic(I, 0)]).is_err());
    }

    #[test]
    fn splitter_cuts_at_pictures_and_keeps_headers_with_them() {
        let mut data = Vec::new();
        data.extend_from_slice(&[0, 0, 1, SEQUENCE_HEADER, 1, 2]);
        data.extend_from_slice(&[0, 0, 1, GOP, 0, 0, 0, 0]);
        data.extend_from_slice(&[0, 0, 1, PICTURE, 0, 8, 0xFF, 0xF8]);
        data.extend_from_slice(&[0, 0, 1, 1, 9, 9]);
        data.extend_from_slice(&[0, 0, 1, PICTURE, 0, 0x50, 0xFF, 0xF8]);
        data.extend_from_slice(&[0, 0, 1, 1, 7]);
        data.extend_from_slice(&[0, 0, 1, SEQUENCE_END]);
        let mut s = Splitter::new(1 << 20);
        let mut aus = Vec::new();
        for b in data.chunks(3) {
            aus.extend(s.push(b));
        }
        aus.extend(s.finish());
        assert_eq!(aus.len(), 2);
        assert_eq!(aus.concat_bytes(), data);
        assert!(parse(&aus[1].bytes).seq_end);
        assert!(parse(&aus[0].bytes).gop.is_some());
    }

    trait Concat {
        fn concat_bytes(&self) -> Vec<u8>;
    }
    impl Concat for Vec<Cut> {
        fn concat_bytes(&self) -> Vec<u8> {
            self.iter().flat_map(|c| c.bytes.clone()).collect()
        }
    }

    #[test]
    fn zero_stuffing_after_the_end_stays_with_the_last_access_unit() {
        let mut data = vec![0, 0, 1, SEQUENCE_HEADER, 1, 2];
        data.extend_from_slice(&[0, 0, 1, PICTURE, 0, 8, 0xFF, 0xF8]);
        data.extend_from_slice(&[0, 0, 1, 1, 9, 9]);
        data.extend_from_slice(&[0, 0, 1, SEQUENCE_END, 0, 0]);
        let mut s = Splitter::new(1 << 20);
        let mut aus = s.push(&data);
        aus.extend(s.finish());
        assert_eq!(aus.len(), 1);
        assert_eq!(aus[0].bytes, data);
    }

    #[test]
    fn rates_and_levels() {
        assert_eq!(frame_rate_code(30_000, 1_001), Some(4));
        assert_eq!(frame_rate_code(60_000, 1_001), Some(7));
        assert_eq!(frame_rate_code(120, 4), Some(5));
        assert_eq!(frame_rate_code(29, 1), None);
        // MP@ML, MP@H-14, MP@HL, SP@ML, MP@LL; 4:2:2 profile (escape) and a reserved level
        assert_eq!(rmax(0x48), Some(15_000_000));
        assert_eq!(rmax(0x46), Some(60_000_000));
        assert_eq!(rmax(0x44), Some(80_000_000));
        assert_eq!(rmax(0x58), Some(15_000_000));
        assert_eq!(rmax(0x4A), Some(4_000_000));
        assert_eq!(rmax(0x85), None);
        assert_eq!(rmax(0x49), None);
        assert_eq!(rmax(0x54), None);
    }

    #[test]
    fn splitter_is_bounded_and_resyncs() {
        let mut s = Splitter::new(64);
        let junk = vec![0xAB; 1000];
        assert!(s.push(&junk).is_empty());
        assert!(s.dropped >= 990);
        let mut big = vec![0, 0, 1, PICTURE];
        big.extend(std::iter::repeat_n(0x55, 500));
        let out = s.push(&big);
        assert!(out.iter().any(|c| c.oversize));
        assert!(out.iter().all(|c| c.bytes.len() <= 68));
    }
}
