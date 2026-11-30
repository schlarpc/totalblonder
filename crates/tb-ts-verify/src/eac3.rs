//! E-AC-3 framing (A/52 Annex E): syncframes, their substreams and the access units they
//! make (A/52 Annex G §G3.3: the frames that give 1,536 samples of every substream).
//!
//! A syncframe begins with syncword 0x0B77. `bsid` sits in the same place in AC-3 and E-AC-3
//! frames; 0 to 10 is AC-3 syntax (A/52 §5.4.1, size from frmsizecod) and 11 to 16 E-AC-3
//! syntax (Annex E §E2.3.1, size from frmsiz). The bit stream information (Table E1.2) is
//! read as far as `bsmod`.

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
}

impl Eac3Header {
    /// Independent substream 0: the frames that begin access units.
    pub(crate) fn primary(&self) -> bool {
        self.strmtyp != 1 && self.substreamid == 0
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
    })
}

/// Reads an E-AC-3 frame's bit stream information up to `bsmod` (Table E1.2). `None` when the
/// bytes kept end first.
fn bsmod(frame: &[u8], h: &Eac3Header) -> Option<u8> {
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
        b.skip(16)?; // chanmap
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

    /// Restarts by hunting for a syncword (after lost packets).
    pub(crate) fn resync(&mut self) {
        self.hunting = true;
        self.hdr.clear();
        self.in_frame = false;
        self.left = 0;
        self.prev_0b = false;
        self.au_blocks = 0;
    }

    fn header_done(&mut self, h: Eac3Header, end: u64, ev: &mut Vec<EsEvent>) {
        let mut h = h;
        if h.bsid > 10 {
            h.bsmod = bsmod(&self.hdr, &h);
        }
        self.frames += 1;
        if h.primary() {
            if self.au_blocks.is_multiple_of(6) {
                self.au_blocks = 0;
                ev.push(EsEvent::AuStart { off: self.hdr_off });
            }
            self.au_blocks = self.au_blocks.saturating_add(h.blocks);
            self.last = Some(h);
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
        if self.head.is_some_and(|h| h.primary()) && self.au_blocks >= 6 {
            ev.push(EsEvent::AuEnd { off: end });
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
