//! E-AC-3 framing (A/52 Annex E): syncframes, their substreams and the access units they
//! make (A/52 Annex G §G3.3: the frames that give 1,536 samples of every substream).
//!
//! A syncframe begins with syncword 0x0B77. `bsid` sits in the same place in AC-3 and E-AC-3
//! frames; 0 to 10 is AC-3 syntax (A/52 §5.4.1, size from frmsizecod) and 11 to 16 E-AC-3
//! syntax (Annex E §E2.3.1, size from frmsiz). The bit stream information (Table E1.2) is
//! read as far as `bsmod`, with `chanmap` on the way.
//!
//! An access unit is a frame of independent substream 0 (or an AC-3 frame) with the frames of
//! the other substreams that follow it up to the next one (A/52 §E2.3.1.2, p.160; §G3.3,
//! p.259): for 7.1, independent substream 0 and its dependent substream (A/53-6 §10.3).
//! [`Eac3Au`] sums one up: its substreams, its size and the channels of its main program.

use crate::bits::Bits;
use crate::es::EsEvent;

/// Bytes of a syncframe kept to read its bit stream information.
const BSI_BYTES: usize = 64;

/// The fields of one syncframe the checks use.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Eac3Header {
    /// 0 independent, 1 dependent, 2 converted from AC-3 (strmtyp, Table E2.1); AC-3 frames
    /// count as 0.
    pub(crate) strmtyp: u8,
    pub(crate) substreamid: u8,
    /// Frame size, bytes.
    pub(crate) size: usize,
    /// Sample rate, Hz.
    pub(crate) rate: u32,
    pub(crate) fscod: u8,
    /// Audio blocks of 256 samples per frame: 1, 2, 3 or 6.
    pub(crate) blocks: u8,
    pub(crate) acmod: u8,
    pub(crate) lfeon: bool,
    pub(crate) bsid: u8,
    /// bsmod from the informational metadata, when the frame carries it.
    pub(crate) bsmod: Option<u8>,
    /// chanmap of a dependent substream, when chanmape is 1 (A/52 §E2.3.1.8).
    pub(crate) chanmap: Option<u16>,
}

impl Eac3Header {
    /// Independent substream 0: the frames that begin access units.
    pub(crate) fn primary(&self) -> bool {
        self.strmtyp != 1 && self.substreamid == 0
    }

    /// The channel locations the frame codes, as chanmap bits (A/52 Table E2.5, p.162; bit 0
    /// of the table, Left, is the most significant): its chanmap, or those of acmod (Table 5.8)
    /// and lfeon. The one surround of 2/1 and 3/1 is the center surround.
    pub(crate) fn locations(&self) -> u16 {
        if let Some(m) = self.chanmap {
            return m;
        }
        const L: u16 = 1 << 15;
        const C: u16 = 1 << 14;
        const R: u16 = 1 << 13;
        const LS: u16 = 1 << 12;
        const RS: u16 = 1 << 11;
        const CS: u16 = 1 << 8;
        let fronts = match self.acmod {
            1 => C,
            3 | 5 | 7 => L | C | R,
            _ => L | R,
        };
        let surrounds = match self.acmod {
            4 | 5 => CS,
            6 | 7 => LS | RS,
            _ => 0,
        };
        fronts | surrounds | u16::from(self.lfeon)
    }
}

/// The chanmap bits that stand for a pair of channels (A/52 Table E2.5: Lc/Rc, Lrs/Rrs,
/// Lsd/Rsd, Lw/Rw, Vhl/Vhr, Lts/Rts).
const PAIRS: u16 = (1 << 10) | (1 << 9) | (1 << 6) | (1 << 5) | (1 << 4) | (1 << 2);

/// Channels at chanmap locations `m`, a pair bit counting two.
pub(crate) fn location_channels(m: u16) -> u32 {
    m.count_ones() + (m & PAIRS).count_ones()
}

/// One E-AC-3 access unit as the checks need it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Eac3Au {
    /// Its frame of independent substream 0.
    pub(crate) main: Eac3Header,
    /// Independent substreams, AC-3 counted.
    pub(crate) independent: u8,
    /// Dependent substreams.
    pub(crate) dependent: u8,
    /// The id of an independent substream other than 0 that a dependent substream follows.
    pub(crate) dependent_of: Option<u8>,
    /// The channel locations of the main program: independent substream 0 with its
    /// dependent substreams (A/52 §E3.8.2, p.228).
    pub(crate) locations: u16,
    /// Bytes of all its frames.
    pub(crate) bytes: usize,
    /// A frame of another substream that is not E-AC-3 syntax (an AC-3 frame after the first).
    pub(crate) ac3_inside: bool,
    /// The substream id of the last independent frame read.
    last_independent: u8,
}

impl Eac3Au {
    /// The channels of the main program, LFE counted.
    pub(crate) fn channels(&self) -> u32 {
        location_channels(self.locations)
    }

    /// The bit rate of all its substreams, kbit/s.
    pub(crate) fn kbps(&self) -> f64 {
        self.bytes as f64 * 8.0 * f64::from(self.main.rate)
            / (256.0 * f64::from(self.main.blocks.max(1)))
            / 1000.0
    }

    fn add(&mut self, h: &Eac3Header) {
        self.bytes += h.size;
        if h.bsid <= 10 {
            self.ac3_inside = true;
        }
        if h.strmtyp == 1 {
            self.dependent = self.dependent.saturating_add(1);
            // The last independent substream so far is the one it belongs to.
            match self.dependent_of {
                _ if self.last_independent == 0 => {
                    self.locations |= h.locations();
                }
                None => self.dependent_of = Some(self.last_independent),
                Some(_) => {}
            }
        } else {
            self.independent = self.independent.saturating_add(1);
            self.last_independent = h.substreamid;
        }
    }
}

/// AC-3 words per syncframe by frmsizecod / 2 at 48, 44.1 and 32 kHz (A/52 Table 5.18).
const AC3_WORDS: [[u16; 3]; 19] = [
    [64, 69, 96],
    [80, 87, 120],
    [96, 104, 144],
    [112, 121, 168],
    [128, 139, 192],
    [160, 174, 240],
    [192, 208, 288],
    [224, 243, 336],
    [256, 278, 384],
    [320, 348, 480],
    [384, 417, 576],
    [448, 487, 672],
    [512, 557, 768],
    [640, 696, 960],
    [768, 835, 1152],
    [896, 975, 1344],
    [1024, 1114, 1536],
    [1152, 1253, 1728],
    [1280, 1393, 1920],
];

/// Size and the leading fields of a syncframe from its first six bytes.
fn frame_head(h: &[u8]) -> Result<Eac3Header, &'static str> {
    if h[0] != 0x0B || h[1] != 0x77 {
        return Err("no syncword 0x0B77 where the previous syncframe ends");
    }
    let bsid = h[5] >> 3;
    if bsid <= 10 {
        // AC-3 syntax (A/52 §5.4.1).
        let fscod = h[4] >> 6;
        let frmsizecod = h[4] & 0x3F;
        if fscod == 3 || frmsizecod > 37 {
            return Err("an AC-3 syncframe with fscod 11 or frmsizecod above 37");
        }
        let mut words = usize::from(AC3_WORDS[usize::from(frmsizecod / 2)][usize::from(fscod)]);
        if fscod == 1 && frmsizecod & 1 == 1 {
            words += 1;
        }
        return Ok(Eac3Header {
            strmtyp: 0,
            substreamid: 0,
            size: words * 2,
            rate: [48_000, 44_100, 32_000][usize::from(fscod)],
            fscod,
            blocks: 6,
            acmod: 0,
            lfeon: false,
            bsid,
            bsmod: Some(h[5] & 7),
            chanmap: None,
        });
    }
    if bsid > 16 {
        return Err("bsid above 16");
    }
    let strmtyp = h[2] >> 6;
    if strmtyp == 3 {
        return Err("strmtyp 11 (reserved)");
    }
    let frmsiz = (usize::from(h[2] & 7) << 8) | usize::from(h[3]);
    let fscod = h[4] >> 6;
    let (rate, blocks) = if fscod == 3 {
        let fscod2 = (h[4] >> 4) & 3;
        if fscod2 == 3 {
            return Err("fscod 11 with fscod2 11 (reserved)");
        }
        ([24_000, 22_050, 16_000][usize::from(fscod2)], 6)
    } else {
        (
            [48_000, 44_100, 32_000][usize::from(fscod)],
            [1, 2, 3, 6][usize::from((h[4] >> 4) & 3)],
        )
    };
    Ok(Eac3Header {
        strmtyp,
        substreamid: (h[2] >> 3) & 7,
        size: (frmsiz + 1) * 2,
        rate,
        fscod,
        blocks,
        acmod: (h[4] >> 1) & 7,
        lfeon: h[4] & 1 != 0,
        bsid,
        bsmod: None,
        chanmap: None,
    })
}

/// Reads an E-AC-3 frame's bit stream information up to `bsmod` (Table E1.2), and `chanmap`
/// on the way. `None` when the bytes kept end first.
fn read_bsi(frame: &[u8], h: &mut Eac3Header) {
    let mut chanmap = None;
    h.bsmod = bsmod(frame, h, &mut chanmap);
    h.chanmap = chanmap;
}

/// [`read_bsi`]'s reader: bsmod, with chanmap stored on the way.
fn bsmod(frame: &[u8], h: &Eac3Header, chanmap: &mut Option<u16>) -> Option<u8> {
    let mut b = Bits::new(frame.get(2..)?);
    b.skip(2 + 3 + 11 + 2 + 2)?; // strmtyp substreamid frmsiz fscod numblkscod/fscod2
    b.skip(3 + 1 + 5 + 5)?; // acmod lfeon bsid dialnorm
    if b.bit()? {
        b.skip(8)?; // compr
    }
    if h.acmod == 0 {
        b.skip(5)?;
        if b.bit()? {
            b.skip(8)?;
        }
    }
    if h.strmtyp == 1 && b.bit()? {
        *chanmap = Some(b.u(16)? as u16);
    }
    if b.bit()? {
        // mixmdate
        if h.acmod > 2 {
            b.skip(2)?;
        }
        if h.acmod & 1 == 1 && h.acmod > 2 {
            b.skip(6)?;
        }
        if h.acmod & 4 != 0 {
            b.skip(6)?;
        }
        if h.lfeon && b.bit()? {
            b.skip(5)?;
        }
        if h.strmtyp == 0 {
            if b.bit()? {
                b.skip(6)?; // pgmscl
            }
            if h.acmod == 0 && b.bit()? {
                b.skip(6)?;
            }
            if b.bit()? {
                b.skip(6)?; // extpgmscl
            }
            match b.u(2)? {
                1 => b.skip(5)?,
                2 => b.skip(12)?,
                3 => {
                    let len = b.u(5)? as usize;
                    b.skip(8 * (len + 2))?;
                }
                _ => {}
            }
            if h.acmod < 2 {
                if b.bit()? {
                    b.skip(14)?;
                }
                if h.acmod == 0 && b.bit()? {
                    b.skip(14)?;
                }
            }
            if b.bit()? {
                // frmmixcfginfoe
                if h.blocks == 1 {
                    b.skip(5)?;
                } else {
                    for _ in 0..h.blocks {
                        if b.bit()? {
                            b.skip(5)?;
                        }
                    }
                }
            }
        }
    }
    if b.bit()? {
        // infomdate
        return Some(b.u(3)? as u8);
    }
    // No informational metadata: bsmod 0, a complete main service.
    Some(0)
}

/// E-AC-3 framing state.
#[derive(Debug, Clone, Default)]
pub(crate) struct Eac3 {
    hdr: Vec<u8>,
    hdr_off: u64,
    head: Option<Eac3Header>,
    left: usize,
    in_frame: bool,
    hunting: bool,
    prev_0b: bool,
    started: bool,
    /// Blocks of independent substream 0 in the access unit in progress.
    au_blocks: u8,
    /// The access unit in progress, from its first frame of independent substream 0.
    au: Option<Eac3Au>,
    /// The last independent-substream-0 frame (with its bsmod, when read).
    pub(crate) last: Option<Eac3Header>,
    /// Frames read.
    pub(crate) frames: u64,
}

impl Eac3 {
    /// Framing is established and the next byte is not where an access unit is due: inside a
    /// frame, or between the frames of one access unit.
    pub(crate) fn mid_au(&self) -> bool {
        !self.hunting
            && (self.in_frame || !self.hdr.is_empty() || !self.au_blocks.is_multiple_of(6))
    }

    /// Ends the input: the access unit in progress, when its frames are all complete (no
    /// frame cut off, and independent substream 0 has all of its blocks). Its following
    /// frames of other substreams cannot be told from missing ones; it is taken as it is.
    pub(crate) fn finish(&mut self) -> Option<Eac3Au> {
        if self.hunting || self.in_frame || !self.hdr.is_empty() {
            return None;
        }
        if self.au_blocks == 0 || !self.au_blocks.is_multiple_of(6) {
            return None;
        }
        self.au.take()
    }

    /// Restarts by hunting for a syncword (after lost packets).
    pub(crate) fn resync(&mut self) {
        self.hunting = true;
        self.hdr.clear();
        self.in_frame = false;
        self.left = 0;
        self.prev_0b = false;
        self.au_blocks = 0;
        self.au = None;
    }

    fn header_done(&mut self, h: Eac3Header, end: u64, ev: &mut Vec<EsEvent>) {
        let mut h = h;
        if h.bsid > 10 {
            read_bsi(&self.hdr, &mut h);
        }
        self.frames += 1;
        if h.primary() {
            if self.au_blocks.is_multiple_of(6) {
                self.au_blocks = 0;
                if let Some(done) = self.au.take() {
                    ev.push(EsEvent::Eac3Au(done));
                }
                self.au = Some(Eac3Au {
                    main: h,
                    locations: h.locations(),
                    ..Eac3Au::default()
                });
                ev.push(EsEvent::AuStart { off: self.hdr_off });
            }
            self.au_blocks = self.au_blocks.saturating_add(h.blocks);
            self.last = Some(h);
        }
        if let Some(au) = &mut self.au {
            au.add(&h);
        }
        ev.push(EsEvent::Eac3Frame(h));
        self.head = Some(h);
        self.left = h.size.saturating_sub(self.hdr.len());
        self.in_frame = self.left > 0;
        self.hdr.clear();
        if !self.in_frame {
            self.frame_end(end, ev);
        }
    }

    fn frame_end(&mut self, end: u64, ev: &mut Vec<EsEvent>) {
        let Some(h) = self.head else {
            return;
        };
        if self.au_blocks >= 6 && self.au.is_some() {
            if h.primary() {
                ev.push(EsEvent::AuEnd { off: end });
            } else {
                ev.push(EsEvent::AuMore { off: end });
            }
        }
    }

    pub(crate) fn push(&mut self, data: &[u8], base: u64, ev: &mut Vec<EsEvent>) {
        if !self.started {
            self.started = true;
            self.hunting = true;
        }
        let mut i = 0;
        while i < data.len() {
            if self.in_frame {
                let take = self.left.min(data.len() - i);
                self.left -= take;
                i += take;
                if self.left == 0 {
                    self.in_frame = false;
                    self.frame_end(base + i as u64, ev);
                }
                continue;
            }
            if self.hunting {
                let mut found = None;
                if self.prev_0b && data[i] == 0x77 {
                    found = Some(i as i64 - 1);
                } else {
                    for k in i..data.len().saturating_sub(1) {
                        if data[k] == 0x0B && data[k + 1] == 0x77 {
                            found = Some(k as i64);
                            break;
                        }
                    }
                }
                match found {
                    Some(k) => {
                        self.hunting = false;
                        self.prev_0b = false;
                        self.hdr.clear();
                        self.au_blocks = 0;
                        if k < i as i64 {
                            self.hdr.push(0x0B);
                            self.hdr_off = base + i as u64 - 1;
                        } else {
                            i = k as usize;
                            self.hdr_off = base + i as u64;
                        }
                    }
                    None => {
                        self.prev_0b = data.last() == Some(&0x0B);
                        return;
                    }
                }
            }
            if self.hdr.is_empty() {
                self.hdr_off = base + i as u64;
            }
            // Six bytes give the size; then up to BSI_BYTES of the frame for bsmod.
            let want = match self.hdr.get(..6).map(frame_head) {
                Some(Ok(h)) => h.size.min(BSI_BYTES),
                _ => 6,
            };
            let take = want.saturating_sub(self.hdr.len()).min(data.len() - i);
            self.hdr.extend_from_slice(&data[i..i + take]);
            i += take;
            if self.hdr.len() < 6 {
                return;
            }
            match frame_head(&self.hdr[..6]) {
                Ok(h) => {
                    if self.hdr.len() >= h.size.min(BSI_BYTES) {
                        self.header_done(h, base + i as u64, ev);
                    }
                }
                Err(why) => {
                    ev.push(EsEvent::Ac3SyncLost {
                        off: self.hdr_off,
                        why,
                    });
                    let back = self.hdr.len() - 1;
                    self.hdr.clear();
                    self.hunting = true;
                    self.prev_0b = false;
                    self.au_blocks = 0;
                    i = i.saturating_sub(back);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An E-AC-3 syncframe: independent substream 0, 48 kHz, six blocks, 2/0, bsid 16,
    /// informational metadata with bsmod `bsmod`, `size` bytes.
    pub(crate) fn frame(size: usize, bsmod: u8) -> Vec<u8> {
        let mut f = vec![0u8; size];
        f[0] = 0x0B;
        f[1] = 0x77;
        let frmsiz = size / 2 - 1;
        f[2] = (frmsiz >> 8) as u8 & 7;
        f[3] = frmsiz as u8;
        f[4] = 0x34; // fscod 00, numblkscod 11, acmod 010, lfeon 0
        // bsid 16, dialnorm 24 (11000), compre 0, mixmdate 0, infomdate 1, bsmod.
        let mut v: u64 = 0;
        for (x, n) in [
            (16u64, 5),
            (24, 5),
            (0, 1),
            (0, 1),
            (1, 1),
            (u64::from(bsmod), 3),
        ] {
            v = (v << n) | x;
        }
        // 16 bits starting at byte 5.
        f[5] = (v >> 8) as u8;
        f[6] = v as u8;
        f
    }

    /// A dependent substream 0 frame: 2/2, chanmap `chanmap`, `size` bytes.
    pub(crate) fn dependent(size: usize, chanmap: u16) -> Vec<u8> {
        let mut f = vec![0u8; size];
        f[0] = 0x0B;
        f[1] = 0x77;
        let frmsiz = size / 2 - 1;
        f[2] = 0x40 | ((frmsiz >> 8) as u8 & 7); // strmtyp 01, substreamid 0
        f[3] = frmsiz as u8;
        f[4] = 0x3C; // fscod 00, numblkscod 11, acmod 110, lfeon 0
        // bsid 16, dialnorm 24, compre 1 + compr 0, chanmape 1, chanmap, mixmdate 0,
        // infomdate 0.
        let mut v: u64 = 0;
        let mut n_bits = 0;
        for (x, n) in [
            (16u64, 5),
            (24, 5),
            (1, 1),
            (0, 8),
            (1, 1),
            (u64::from(chanmap), 16),
            (0, 1),
            (0, 1),
        ] {
            v = (v << n) | x;
            n_bits += n;
        }
        let v = v << (64 - n_bits);
        for k in 0..6 {
            f[5 + k] = (v >> (56 - 8 * k)) as u8;
        }
        f
    }

    #[test]
    fn a_dependent_substream_belongs_to_the_access_unit() {
        // Two access units of 5.1 (written as 2/0 here) plus Ls Rs Lrs/Rrs.
        let map = (1 << 12) | (1 << 11) | (1 << 9);
        let mut es = frame(1024, 0);
        es.extend(dependent(512, map));
        es.extend(frame(1024, 0));
        es.extend(dependent(512, map));
        es.extend(frame(1024, 0));
        let mut e = Eac3::default();
        let mut ev = Vec::new();
        for (k, c) in es.chunks(184).enumerate() {
            e.push(c, (k * 184) as u64, &mut ev);
        }
        assert_eq!(e.frames, 5);
        let starts: Vec<u64> = ev
            .iter()
            .filter_map(|x| match x {
                EsEvent::AuStart { off } => Some(*off),
                _ => None,
            })
            .collect();
        assert_eq!(starts, vec![0, 1536, 3072]);
        assert!(ev.contains(&EsEvent::AuEnd { off: 1024 }));
        assert!(ev.contains(&EsEvent::AuMore { off: 1536 }));
        let aus: Vec<Eac3Au> = ev
            .iter()
            .filter_map(|x| match x {
                EsEvent::Eac3Au(a) => Some(*a),
                _ => None,
            })
            .collect();
        assert_eq!(aus.len(), 2);
        let a = aus[0];
        assert_eq!((a.independent, a.dependent, a.dependent_of), (1, 1, None));
        assert_eq!(a.bytes, 1536);
        // L R from the core, Ls Rs Lrs Rrs from the dependent: six channels.
        assert_eq!(a.channels(), 6);
        assert_eq!(a.kbps(), 384.0);
        let dep_hdr = ev.iter().find_map(|x| match x {
            EsEvent::Eac3Frame(h) if h.strmtyp == 1 => Some(*h),
            _ => None,
        });
        assert_eq!(dep_hdr.and_then(|h| h.chanmap), Some(map));
        assert!(!e.mid_au());
    }

    #[test]
    fn frames_and_bsmod() {
        let mut es = frame(1024, 0);
        es.extend(frame(1024, 2));
        let mut e = Eac3::default();
        let mut ev = Vec::new();
        for (k, c) in es.chunks(184).enumerate() {
            e.push(c, (k * 184) as u64, &mut ev);
        }
        assert_eq!(e.frames, 2);
        assert_eq!(
            e.last.map(|h| (h.size, h.blocks, h.acmod, h.bsid, h.bsmod)),
            Some((1024, 6, 2, 16, Some(2)))
        );
        assert!(ev.contains(&EsEvent::AuStart { off: 1024 }));
        assert!(ev.contains(&EsEvent::AuEnd { off: 2048 }));
        assert!(!e.mid_au());
    }
}
