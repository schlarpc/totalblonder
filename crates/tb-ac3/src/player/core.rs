//! One substream's decoder: a syncframe (AC-3, A/52 Table 5.3; or E-AC-3, Table E1.3–E1.4)
//! down to PCM per coded channel.
//!
//! Both syntaxes share one block decoder, as the standard shares one audio block with switches
//! (Annex E §E1, p.137): the E-AC-3 fields that AC-3 does not have are read where `af` (the
//! frame's audfrm) is present. What it decodes: every sample rate of AC-3 (48, 44.1, 32 kHz),
//! all audio coding modes including 1+1, the LFE channel, coupling with phase flags, rematrixing,
//! delta bit allocation, dither, block switching, dynrng, dynrng2, compr, compr2; in E-AC-3,
//! one to six blocks per frame, both exponent strategy forms, the three SNR offset strategies,
//! standard coupling, and the program scale factors. What it refuses with
//! [`FrameError::Unsupported`]: the E-AC-3 coding tools that change the transform or the
//! spectrum (adaptive hybrid transform, spectral extension, enhanced coupling) and E-AC-3
//! reduced sample rates (fscod 3). Transient pre-noise processing, which is optional
//! post-processing (A/52 §E3.7), is read and not applied.

use super::bitalloc::{self, Codes, Delta};
use super::imdct::Imdct;
use super::reader::Reader;
use super::{Drc, FrameError};
use crate::eac3::parse::{self as eac3p, StreamType};
use crate::quantize::mantissa_value;
use crate::tables::{DEFAULT_CPL_BAND_STRUCT, LFE_END_MANT, N_COEFS, REMATRIX_BAND_EDGES};

/// Index of the LFE channel in the per-channel arrays.
const LFE: usize = 5;
/// Index of the coupling channel in the per-channel arrays.
const CPL: usize = 6;
/// Full-bandwidth channels at most.
const MAX_FBW: usize = 5;

/// What a decoded frame says that the mixer and the caller need.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct FrameInfo {
    /// acmod.
    pub acmod: u8,
    /// lfeon.
    pub lfeon: bool,
    /// Samples per second.
    pub sample_rate: u32,
    /// Audio blocks: 6 for AC-3, 1, 2, 3 or 6 for E-AC-3.
    pub blocks: usize,
    /// Lo/Ro center mix level in effect (A/52 Table 5.9; Annex D Table D2.5).
    pub clev: f32,
    /// Lo/Ro surround mix level in effect (A/52 Table 5.10; Annex D Table D2.6).
    pub slev: f32,
}

impl FrameInfo {
    /// Full-bandwidth channels (A/52 Table 5.8).
    pub fn nfchans(&self) -> usize {
        [2, 1, 2, 3, 3, 4, 4, 5][usize::from(self.acmod & 7)]
    }

    /// Coded channels, LFE included.
    pub fn channels(&self) -> usize {
        self.nfchans() + usize::from(self.lfeon)
    }
}

/// The frame's facts the blocks need.
#[derive(Debug, Clone, Copy)]
struct Hdr {
    acmod: u8,
    nf: usize,
    lfeon: bool,
    fscod: usize,
    blocks: usize,
    /// compr, compr2.
    compr: [Option<u8>; 2],
    /// Program scale factors as gains (E-AC-3 pgmscl, pgmscl2).
    pgmscl: [f32; 2],
    clev: f32,
    slev: f32,
    sample_rate: u32,
}

/// E-AC-3 audfrm (A/52 Table E1.3, p.144–147).
#[derive(Debug, Clone, Copy, Default)]
struct AudFrm {
    strmtyp0: bool,
    blkswe: bool,
    dithflage: bool,
    bamode: bool,
    frmfgaincode: bool,
    dbaflde: bool,
    skipflde: bool,
    snroffststr: u8,
    frmcsnr: u8,
    frmfsnr: u8,
    cplstre: [bool; 6],
    cplinu: [bool; 6],
    cplexpstr: [u8; 6],
    chexpstr: [[u8; MAX_FBW]; 6],
    lfeexpstr: [bool; 6],
}

/// The state that carries from block to block within a frame.
#[derive(Debug, Clone)]
struct St {
    exps: [[u8; N_COEFS]; 7],
    exps_ok: [bool; 7],
    bap: [[u8; N_COEFS]; 7],
    end: [usize; 7],
    dirty: [bool; 7],
    blksw: [bool; MAX_FBW],
    dithflag: [bool; MAX_FBW],
    dynrng: [u8; 2],
    cplinu: bool,
    chincpl: [bool; MAX_FBW],
    phsflginu: bool,
    cplbegf: usize,
    cplendf: usize,
    bndstrc: [bool; 18],
    /// Coupling band of each coupling sub-band.
    sb_band: [u8; 18],
    ncplbnd: usize,
    cpl_seen: bool,
    cplco: [[f32; 18]; MAX_FBW],
    cplco_ok: [bool; MAX_FBW],
    phsflg: [bool; 18],
    firstcplleak: bool,
    leak: Option<(u8, u8)>,
    rematflg: [bool; 4],
    codes: Option<Codes>,
    csnr: u8,
    fsnr: [u8; 7],
    fgain: [u8; 7],
    snr_ok: bool,
    delta: [Delta; 7],
}

impl St {
    fn new() -> Self {
        Self {
            exps: [[0; N_COEFS]; 7],
            exps_ok: [false; 7],
            bap: [[0; N_COEFS]; 7],
            end: [0; 7],
            dirty: [true; 7],
            blksw: [false; MAX_FBW],
            dithflag: [true; MAX_FBW],
            dynrng: [0; 2],
            cplinu: false,
            chincpl: [false; MAX_FBW],
            phsflginu: false,
            cplbegf: 0,
            cplendf: 0,
            bndstrc: [false; 18],
            sb_band: [0; 18],
            ncplbnd: 0,
            cpl_seen: false,
            cplco: [[0.0; 18]; MAX_FBW],
            cplco_ok: [false; MAX_FBW],
            phsflg: [false; 18],
            firstcplleak: true,
            leak: None,
            rematflg: [false; 4],
            codes: None,
            csnr: 0,
            fsnr: [0; 7],
            fgain: [4; 7],
            snr_ok: false,
            delta: [Delta::default(); 7],
        }
    }

    fn cplstrtmant(&self) -> usize {
        self.cplbegf * 12 + 37
    }

    fn cplendmant(&self) -> usize {
        (self.cplendf + 3) * 12 + 37
    }
}

/// Grouped mantissas of one block, shared across its channels (A/52 §7.3.5, p.79–80).
#[derive(Debug, Default)]
struct Ungroup {
    buf: [[f32; 3]; 3],
    left: [usize; 3],
}

/// Values of the symmetric quantizers by code, bap 1..=5 (A/52 Tables 7.19–7.23).
fn sym(bap: u8, code: u32) -> f32 {
    mantissa_value(bap, code)
}

/// A 32-bit linear congruential generator for dither; any reasonably random sequence will do
/// (A/52 §7.3.4, p.78).
#[derive(Debug, Clone)]
struct Dither(u32);

impl Dither {
    /// Uniform in ±0.707, the optimum scaling of §7.3.4.
    #[inline]
    fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        ((self.0 >> 8) as f32 * (2.0 / 16_777_216.0) - 1.0) * std::f32::consts::FRAC_1_SQRT_2
    }
}

/// The decoder of one substream: overlap state, the transform, and the PCM of the last frame.
#[derive(Debug, Clone)]
pub(crate) struct Substream {
    imdct: Imdct,
    delay: [[f32; 256]; 6],
    dither: Dither,
    st: St,
    coefs: [[f32; N_COEFS]; 7],
    /// 2^-e for exponents 0..=24.
    scale: [f32; 25],
    /// PCM of the last frame per coded channel (full-bandwidth in order, then LFE), 256 per
    /// block.
    pub pcm: [[f32; 1536]; 6],
}

impl Default for Substream {
    fn default() -> Self {
        Self::new()
    }
}

/// Lo/Ro center mix levels, lorocmixlev (A/52 Annex D Table D2.5, p.134).
const LORO_CLEV: [f32; 8] = [1.414, 1.189, 1.0, 0.841, 0.707, 0.595, 0.5, 0.0];
/// Lo/Ro surround mix levels, lorosurmixlev (A/52 Annex D Table D2.6, p.135); the reserved
/// codes 0–2 read as 0.841, as the clause says.
const LORO_SLEV: [f32; 8] = [0.841, 0.841, 0.841, 0.841, 0.707, 0.595, 0.5, 0.0];
/// cmixlev (A/52 Table 5.9, p.39); the reserved code reads as the intermediate 0.595 (§7.8.2).
const CLEV: [f32; 4] = [0.707, 0.595, 0.5, 0.595];
/// surmixlev (A/52 Table 5.10, p.39); the reserved code reads as the intermediate 0.5 (§5.4.2.5).
const SLEV: [f32; 4] = [0.707, 0.5, 0.0, 0.5];

/// The gain of a program scale factor (A/52 §E2.3.1.13, p.163): 0 mutes, 1..=63 is −50 dB to
/// +12 dB in 1 dB steps.
fn pgmscl_gain(code: Option<u32>) -> f32 {
    match code {
        None => 1.0,
        Some(0) => 0.0,
        Some(c) => 10f32.powf((c as f32 - 51.0) / 20.0),
    }
}

impl Substream {
    /// A decoder with silent history.
    pub(crate) fn new() -> Self {
        Self {
            imdct: Imdct::new(),
            delay: [[0.0; 256]; 6],
            dither: Dither(0x1234_5678),
            st: St::new(),
            coefs: [[0.0; N_COEFS]; 7],
            scale: std::array::from_fn(|e| (-(e as f32)).exp2()),
            pcm: [[0.0; 1536]; 6],
        }
    }

    /// Forgets the overlap: the next frame starts from silence.
    pub(crate) fn reset(&mut self) {
        self.delay = [[0.0; 256]; 6];
    }

    /// Decodes one syncframe whose CRC has been checked: `buf[..len]` is the frame and `buf`
    /// has [`super::reader::PAD`] more bytes. The PCM is in [`Substream::pcm`].
    pub(crate) fn decode(
        &mut self,
        buf: &[u8],
        len: usize,
        drc: Drc,
        dither: bool,
    ) -> Result<FrameInfo, FrameError> {
        let bsid = buf.get(5).map_or(0, |b| b >> 3);
        let mut r = Reader::new(buf, len);
        let (hdr, af) = match bsid {
            0..=8 => (ac3_header(&mut r)?, None),
            11..=16 => {
                let (h, af) = eac3_header(buf.get(..len).ok_or(FrameError::Truncated)?, &mut r)?;
                (h, Some(af))
            }
            _ => return Err(FrameError::Unsupported("bsid 9, 10 or above 16")),
        };
        self.st = St::new();
        if af.is_some() {
            self.st.codes = Some(Codes::EAC3_DEFAULT);
        }
        let nch = hdr.nf + usize::from(hdr.lfeon);
        for blk in 0..hdr.blocks {
            self.block(&mut r, &hdr, af.as_ref(), blk, dither)?;
            // Dynamic range: one gain per block for Ch1 and, in 1+1, one for Ch2 (§7.7.1.2).
            let gains = [0, 1].map(|i| drc.gain(self.st.dynrng[i], hdr.compr[i]) * hdr.pgmscl[i]);
            for slot in 0..nch {
                let ch = if slot < hdr.nf { slot } else { LFE };
                let g = if hdr.acmod == 0 && slot == 1 {
                    gains[1]
                } else {
                    gains[0]
                };
                if g != 1.0 {
                    for c in &mut self.coefs[ch] {
                        *c *= g;
                    }
                }
                let short = ch < MAX_FBW && self.st.blksw[ch];
                let out: &mut [f32; 256] = (&mut self.pcm[slot][blk * 256..blk * 256 + 256])
                    .try_into()
                    .map_err(|_| FrameError::Invalid("block index"))?;
                self.imdct
                    .block(&self.coefs[ch], short, &mut self.delay[slot], out);
            }
        }
        Ok(FrameInfo {
            acmod: hdr.acmod,
            lfeon: hdr.lfeon,
            sample_rate: hdr.sample_rate,
            blocks: hdr.blocks,
            clev: hdr.clev,
            slev: hdr.slev,
        })
    }

    #[allow(
        clippy::too_many_lines,
        clippy::needless_range_loop,
        reason = "the standard's syntax, in its order; a channel indexes several arrays"
    )]
    fn block(
        &mut self,
        r: &mut Reader<'_>,
        h: &Hdr,
        af: Option<&AudFrm>,
        blk: usize,
        dither_on: bool,
    ) -> Result<(), FrameError> {
        let nf = h.nf;
        let acmod = h.acmod;
        let st = &mut self.st;
        let invalid = FrameError::Invalid;

        // Block switch and dither flags.
        if af.is_none_or(|a| a.blkswe) {
            for s in &mut st.blksw[..nf] {
                *s = r.flag()?;
            }
        } else {
            st.blksw = [false; MAX_FBW];
        }
        if af.is_none_or(|a| a.dithflage) {
            for d in &mut st.dithflag[..nf] {
                *d = r.flag()?;
            }
        } else {
            st.dithflag = [true; MAX_FBW];
        }
        // Dynamic range (§7.7.1.2: when absent, the previous block's; 0 dB in block 0).
        if r.flag()? {
            st.dynrng[0] = r.get(8)? as u8;
        }
        if acmod == 0 && r.flag()? {
            st.dynrng[1] = r.get(8)? as u8;
        }
        // Spectral extension strategy (E-AC-3).
        if af.is_some() {
            let spxstre = blk == 0 || r.flag()?;
            if spxstre && r.flag()? {
                return Err(FrameError::Unsupported("E-AC-3 spectral extension"));
            }
        }
        // Coupling strategy.
        let (cplstre, cplinu) = match af {
            None => {
                let s = r.flag()?;
                if blk == 0 && !s {
                    return Err(invalid("cplstre = 0 in block 0"));
                }
                let inu = if s { r.flag()? } else { st.cplinu };
                (s, inu)
            }
            Some(a) => (a.cplstre[blk], a.cplinu[blk]),
        };
        if cplstre {
            st.dirty = [true; 7];
            if cplinu {
                if af.is_some() && r.flag()? {
                    return Err(FrameError::Unsupported("E-AC-3 enhanced coupling"));
                }
                if af.is_some() && acmod == 2 {
                    st.chincpl = [true, true, false, false, false];
                } else {
                    for c in &mut st.chincpl[..nf] {
                        *c = r.flag()?;
                    }
                }
                st.phsflginu = acmod == 2 && r.flag()?;
                st.cplbegf = r.get(4)? as usize;
                st.cplendf = r.get(4)? as usize;
                if st.cplbegf > st.cplendf + 2 {
                    return Err(invalid("cplbegf above cplendf + 2"));
                }
                let ncplsubnd = 3 + st.cplendf - st.cplbegf;
                let explicit = af.is_none() || r.flag()?;
                if explicit {
                    for sb in st.cplbegf + 1..st.cplbegf + ncplsubnd {
                        st.bndstrc[sb] = r.flag()?;
                    }
                } else if !st.cpl_seen {
                    // §E2.3.3.15: the default structure in the frame's first coupling block.
                    st.bndstrc = DEFAULT_CPL_BAND_STRUCT;
                }
                st.cpl_seen = true;
                let mut band = 0u8;
                for sb in st.cplbegf..st.cplbegf + ncplsubnd {
                    if sb > st.cplbegf && !st.bndstrc[sb] {
                        band += 1;
                    }
                    st.sb_band[sb] = band;
                }
                st.ncplbnd = usize::from(band) + 1;
            } else {
                st.chincpl = [false; MAX_FBW];
                st.cplco_ok = [false; MAX_FBW];
                st.phsflginu = false;
                st.firstcplleak = true;
            }
        }
        st.cplinu = cplinu;
        // Coupling coordinates and phase flags (§7.4.3).
        if cplinu {
            let mut any = false;
            for ch in 0..nf {
                if !st.chincpl[ch] {
                    st.cplco_ok[ch] = false;
                    continue;
                }
                let cplcoe = if af.is_some() && !st.cplco_ok[ch] {
                    true
                } else {
                    r.flag()?
                };
                if cplcoe {
                    any = true;
                    let mstr = r.get(2)? as i32;
                    for bnd in 0..st.ncplbnd {
                        let e = r.get(4)? as i32;
                        let m = r.get(4)? as f32;
                        let t = if e == 15 { m / 16.0 } else { (m + 16.0) / 32.0 };
                        st.cplco[ch][bnd] = t * (-((e + 3 * mstr) as f32)).exp2();
                    }
                    st.cplco_ok[ch] = true;
                } else if !st.cplco_ok[ch] {
                    return Err(invalid("coupling coordinates missing"));
                }
            }
            if acmod == 2 && st.phsflginu && any {
                for f in &mut st.phsflg[..st.ncplbnd] {
                    *f = r.flag()?;
                }
            }
        }
        // Rematrixing (§7.5.2; nrematbd §E3.3.2).
        let nrematbd = if !cplinu || st.cplbegf > 2 {
            4
        } else if st.cplbegf > 0 {
            3
        } else {
            2
        };
        if acmod == 2 {
            let rematstr = (af.is_some() && blk == 0) || r.flag()?;
            if rematstr {
                st.rematflg = [false; 4];
                for f in &mut st.rematflg[..nrematbd] {
                    *f = r.flag()?;
                }
            }
        }
        // Exponent strategies.
        let mut chexpstr = [0u8; MAX_FBW];
        let (cplexpstr, lfeexpstr) = match af {
            None => {
                let c = if cplinu { r.get(2)? as u8 } else { 0 };
                for s in &mut chexpstr[..nf] {
                    *s = r.get(2)? as u8;
                }
                let l = h.lfeon && r.flag()?;
                (c, l)
            }
            Some(a) => {
                chexpstr = a.chexpstr[blk];
                (if cplinu { a.cplexpstr[blk] } else { 0 }, a.lfeexpstr[blk])
            }
        };
        // Bandwidth (§7.1.3).
        for ch in 0..nf {
            if cplinu && st.chincpl[ch] {
                st.end[ch] = st.cplstrtmant();
            } else if chexpstr[ch] != 0 {
                let bw = r.get(6)? as usize;
                if bw > 60 {
                    return Err(invalid("chbwcod above 60"));
                }
                st.end[ch] = (bw + 12) * 3 + 37;
            }
        }
        st.end[LFE] = LFE_END_MANT;
        st.end[CPL] = st.cplendmant();
        // Exponents (§7.1.3).
        if cplinu {
            if cplexpstr != 0 {
                let gs = 3usize << (cplexpstr - 1);
                let (start, end) = (st.cplstrtmant(), st.cplendmant());
                let abs = (r.get(4)? as i32) << 1;
                let n = (end - start) / gs;
                decode_exps(r, abs, n, gs, &mut st.exps[CPL][start..end])?;
                st.exps_ok[CPL] = true;
                st.dirty[CPL] = true;
            } else if !st.exps_ok[CPL] {
                return Err(invalid("coupling exponents missing"));
            }
        }
        for ch in 0..nf {
            if chexpstr[ch] != 0 {
                let gs = 3usize << (chexpstr[ch] - 1);
                let end = st.end[ch];
                let n = (end - 1 + gs - 3) / gs;
                let abs = r.get(4)? as i32;
                st.exps[ch][0] = abs as u8;
                decode_exps(r, abs, n, gs, &mut st.exps[ch][1..])?;
                r.get(2)?; // gainrng
                st.exps_ok[ch] = true;
                st.dirty[ch] = true;
            } else if !st.exps_ok[ch] {
                return Err(invalid("exponent reuse with no exponents"));
            }
        }
        if h.lfeon {
            if lfeexpstr {
                let abs = r.get(4)? as i32;
                st.exps[LFE][0] = abs as u8;
                decode_exps(r, abs, 2, 3, &mut st.exps[LFE][1..])?;
                st.exps_ok[LFE] = true;
                st.dirty[LFE] = true;
            } else if !st.exps_ok[LFE] {
                return Err(invalid("LFE exponent reuse with no exponents"));
            }
        }
        // Bit allocation parametric information.
        if af.is_none_or(|a| a.bamode) && r.flag()? {
            st.codes = Some(Codes {
                sdcycod: r.get(2)? as u8,
                fdcycod: r.get(2)? as u8,
                sgaincod: r.get(2)? as u8,
                dbpbcod: r.get(2)? as u8,
                floorcod: r.get(3)? as u8,
            });
            st.dirty = [true; 7];
        }
        match af {
            None => {
                if r.flag()? {
                    st.csnr = r.get(6)? as u8;
                    if cplinu {
                        st.fsnr[CPL] = r.get(4)? as u8;
                        st.fgain[CPL] = r.get(3)? as u8;
                    }
                    for ch in 0..nf {
                        st.fsnr[ch] = r.get(4)? as u8;
                        st.fgain[ch] = r.get(3)? as u8;
                    }
                    if h.lfeon {
                        st.fsnr[LFE] = r.get(4)? as u8;
                        st.fgain[LFE] = r.get(3)? as u8;
                    }
                    st.snr_ok = true;
                    st.dirty = [true; 7];
                }
            }
            Some(a) => {
                if a.snroffststr == 0 {
                    st.csnr = a.frmcsnr;
                    st.fsnr = [a.frmfsnr; 7];
                    st.snr_ok = true;
                } else if blk == 0 || r.flag()? {
                    st.csnr = r.get(6)? as u8;
                    if a.snroffststr == 1 {
                        st.fsnr = [r.get(4)? as u8; 7];
                    } else {
                        if cplinu {
                            st.fsnr[CPL] = r.get(4)? as u8;
                        }
                        for f in &mut st.fsnr[..nf] {
                            *f = r.get(4)? as u8;
                        }
                        if h.lfeon {
                            st.fsnr[LFE] = r.get(4)? as u8;
                        }
                    }
                    st.snr_ok = true;
                    st.dirty = [true; 7];
                }
                let fgain_before = st.fgain;
                if a.frmfgaincode && r.flag()? {
                    if cplinu {
                        st.fgain[CPL] = r.get(3)? as u8;
                    }
                    for g in &mut st.fgain[..nf] {
                        *g = r.get(3)? as u8;
                    }
                    if h.lfeon {
                        st.fgain[LFE] = r.get(3)? as u8;
                    }
                } else {
                    st.fgain = [4; 7];
                }
                if st.fgain != fgain_before {
                    st.dirty = [true; 7];
                }
                if a.strmtyp0 && r.flag()? {
                    r.get(10)?; // convsnroffst
                }
            }
        }
        if cplinu {
            let cplleake = if af.is_some() && st.firstcplleak {
                st.firstcplleak = false;
                true
            } else {
                r.flag()?
            };
            if cplleake {
                st.leak = Some((r.get(3)? as u8, r.get(3)? as u8));
                st.dirty[CPL] = true;
            }
        }
        // Delta bit allocation (§7.2.2.6; deltbae 0 reuse, 1 new, 2 none, 3 reserved).
        if af.is_none_or(|a| a.dbaflde) && r.flag()? {
            let mut deltbae = [0u32; 7];
            if cplinu {
                deltbae[CPL] = r.get(2)?;
            }
            for d in &mut deltbae[..nf] {
                *d = r.get(2)?;
            }
            for ch in (CPL..=CPL).chain(0..nf) {
                if ch == CPL && !cplinu {
                    continue;
                }
                match deltbae[ch] {
                    0 => {}
                    1 => {
                        let d = &mut st.delta[ch];
                        d.active = true;
                        d.nseg = r.get(3)? as usize + 1;
                        for seg in 0..d.nseg {
                            d.offst[seg] = r.get(5)? as u8;
                            d.len[seg] = r.get(4)? as u8;
                            d.ba[seg] = r.get(3)? as u8;
                        }
                    }
                    2 => st.delta[ch].active = false,
                    _ => return Err(invalid("deltbae 3 is reserved")),
                }
            }
            st.dirty = [true; 7];
        }
        // Skip field.
        if af.is_none_or(|a| a.skipflde) && r.flag()? {
            let n = r.get(9)? as usize;
            r.skip(n * 8)?;
        }
        // Bit allocation (§7.2.2) for every channel whose inputs changed.
        let codes = st
            .codes
            .ok_or(invalid("bit allocation parameters missing"))?;
        if !st.snr_ok {
            return Err(invalid("SNR offsets missing"));
        }
        let zero = st.csnr == 0
            && st.fsnr[..nf].iter().all(|&f| f == 0)
            && (!cplinu || st.fsnr[CPL] == 0)
            && (!h.lfeon || st.fsnr[LFE] == 0);
        let chans = (0..nf)
            .chain(h.lfeon.then_some(LFE))
            .chain(cplinu.then_some(CPL));
        for ch in chans {
            if !st.dirty[ch] {
                continue;
            }
            st.dirty[ch] = false;
            let (start, end) = if ch == CPL {
                (st.cplstrtmant(), st.cplendmant())
            } else {
                (0, st.end[ch])
            };
            if zero {
                st.bap[ch][start..end].fill(0);
                continue;
            }
            if ch == CPL && st.leak.is_none() {
                return Err(invalid("coupling leak parameters missing"));
            }
            let snroffset = (((i32::from(st.csnr) - 15) << 4) + i32::from(st.fsnr[ch])) << 2;
            bitalloc::allocate(
                &bitalloc::Channel {
                    exps: &st.exps[ch],
                    start,
                    end,
                    fgaincod: st.fgain[ch],
                    snroffset,
                    leak: if ch == CPL { st.leak } else { None },
                    delta: &st.delta[ch],
                },
                &codes,
                h.fscod,
                &mut st.bap[ch],
            )?;
        }
        // Mantissas (§7.3), with the coupling channel after the first coupled channel.
        let mut ug = Ungroup::default();
        let mut got_cpl = false;
        let scale = &self.scale;
        let dither = &mut self.dither;
        for ch in 0..nf {
            let end = st.end[ch];
            let d = dither_on && st.dithflag[ch];
            read_mantissas(
                r,
                &mut ug,
                &st.exps[ch],
                &st.bap[ch],
                0,
                end,
                scale,
                d.then_some(&mut *dither),
                &mut self.coefs[ch],
            )?;
            self.coefs[ch][end..].fill(0.0);
            if cplinu && st.chincpl[ch] && !got_cpl {
                let (s, e) = (st.cplstrtmant(), st.cplendmant());
                read_mantissas(
                    r,
                    &mut ug,
                    &st.exps[CPL],
                    &st.bap[CPL],
                    s,
                    e,
                    scale,
                    None,
                    &mut self.coefs[CPL],
                )?;
                got_cpl = true;
            }
        }
        if h.lfeon {
            read_mantissas(
                r,
                &mut ug,
                &st.exps[LFE],
                &st.bap[LFE],
                0,
                LFE_END_MANT,
                scale,
                None,
                &mut self.coefs[LFE],
            )?;
            self.coefs[LFE][LFE_END_MANT..].fill(0.0);
        }
        // Decoupling (§7.4.3): chmant = cplmant · cplco · 8, the right channel negated in a band
        // whose phase flag is set (2/0); a zero-bit coupling mantissa gets the channel's own
        // dither, scaled by the coupling exponent, after decoupling (§7.3.4).
        if cplinu {
            let (s, e) = (st.cplstrtmant(), st.cplendmant());
            for ch in 0..nf {
                if !st.chincpl[ch] {
                    continue;
                }
                let d = dither_on && st.dithflag[ch];
                for bin in s..e {
                    let sb = (bin - 37) / 12;
                    let band = usize::from(st.sb_band[sb]);
                    let mut co = st.cplco[ch][band] * 8.0;
                    if acmod == 2 && ch == 1 && st.phsflginu && st.phsflg[band] {
                        co = -co;
                    }
                    let v = if st.bap[CPL][bin] == 0 {
                        if d {
                            dither.next() * scale[usize::from(st.exps[CPL][bin])]
                        } else {
                            0.0
                        }
                    } else {
                        self.coefs[CPL][bin]
                    };
                    self.coefs[ch][bin] = v * co;
                }
                self.coefs[ch][e..].fill(0.0);
            }
        }
        // Rematrixing (§7.5.4), up to the lower of the two bandwidths.
        if acmod == 2 {
            let end = st.end[0].min(st.end[1]);
            for band in 0..nrematbd {
                if !st.rematflg[band] {
                    continue;
                }
                let lo = REMATRIX_BAND_EDGES[band];
                let hi = REMATRIX_BAND_EDGES[band + 1].min(end);
                let (left, right) = self.coefs.split_at_mut(1);
                for k in lo..hi.max(lo) {
                    let (l, r) = (left[0][k], right[0][k]);
                    left[0][k] = l + r;
                    right[0][k] = l - r;
                }
            }
        }
        Ok(())
    }
}

/// Differential exponents (§7.1.3): `n` groups of three 5-level deltas from `prev`, each
/// exponent repeated `gs / 3` times (group size `gs` = 3, 6 or 12); into `out` in order. Fails on a group above 124 or an
/// exponent outside 0..=24 (§7.10.2 condition 17).
fn decode_exps(
    r: &mut Reader<'_>,
    mut prev: i32,
    n: usize,
    gs: usize,
    out: &mut [u8],
) -> Result<(), FrameError> {
    let rep = gs / 3;
    let mut i = 0;
    for _ in 0..n {
        let g = r.get(7)?;
        if g > 124 {
            return Err(FrameError::Invalid("exponent group above 124"));
        }
        for d in [g / 25, (g % 25) / 5, g % 5] {
            prev += d as i32 - 2;
            if !(0..=24).contains(&prev) {
                return Err(FrameError::Invalid("exponent outside 0..=24"));
            }
            for _ in 0..rep {
                if let Some(o) = out.get_mut(i) {
                    *o = prev as u8;
                }
                i += 1;
            }
        }
    }
    Ok(())
}

/// Reads and dequantizes the mantissas of `bins start..end` (§7.3): a zero-bit mantissa is
/// dither when `dither` is given, else zero.
#[allow(clippy::too_many_arguments)]
fn read_mantissas(
    r: &mut Reader<'_>,
    ug: &mut Ungroup,
    exps: &[u8; N_COEFS],
    bap: &[u8; N_COEFS],
    start: usize,
    end: usize,
    scale: &[f32; 25],
    mut dither: Option<&mut Dither>,
    out: &mut [f32; N_COEFS],
) -> Result<(), FrameError> {
    let invalid = FrameError::Invalid;
    for bin in start..end.min(N_COEFS) {
        let b = bap[bin];
        let m = match b {
            0 => match dither.as_deref_mut() {
                Some(d) => d.next(),
                None => {
                    out[bin] = 0.0;
                    continue;
                }
            },
            1 | 2 | 4 => {
                let gi = usize::from(b >> 1); // 1 → 0, 2 → 1, 4 → 2
                if ug.left[gi] == 0 {
                    match b {
                        1 => {
                            let g = r.get(5)?;
                            if g > 26 {
                                return Err(invalid("bap 1 group above 26"));
                            }
                            ug.buf[0] = [sym(1, g / 9), sym(1, (g % 9) / 3), sym(1, g % 3)];
                            ug.left[0] = 3;
                        }
                        2 => {
                            let g = r.get(7)?;
                            if g > 124 {
                                return Err(invalid("bap 2 group above 124"));
                            }
                            ug.buf[1] = [sym(2, g / 25), sym(2, (g % 25) / 5), sym(2, g % 5)];
                            ug.left[1] = 3;
                        }
                        _ => {
                            let g = r.get(7)?;
                            if g > 120 {
                                return Err(invalid("bap 4 group above 120"));
                            }
                            ug.buf[2] = [sym(4, g / 11), sym(4, g % 11), 0.0];
                            ug.left[2] = 2;
                        }
                    }
                }
                let n = if gi == 2 { 2 } else { 3 };
                let v = ug.buf[gi][n - ug.left[gi]];
                ug.left[gi] -= 1;
                v
            }
            3 => {
                let c = r.get(3)?;
                if c > 6 {
                    return Err(invalid("bap 3 code 7"));
                }
                sym(3, c)
            }
            5 => {
                let c = r.get(4)?;
                if c > 14 {
                    return Err(invalid("bap 5 code 15"));
                }
                sym(5, c)
            }
            6..=15 => {
                let bits: u32 = match b {
                    14 => 14,
                    15 => 16,
                    _ => u32::from(b) - 1,
                };
                let c = r.get(bits)?;
                let shift = 32 - bits;
                ((c << shift) as i32 >> shift) as f32 / (1u32 << (bits - 1)) as f32
            }
            _ => return Err(invalid("bap above 15")),
        };
        out[bin] = m * scale[usize::from(exps[bin]).min(24)];
    }
    Ok(())
}

/// syncinfo and bsi of AC-3 (A/52 Tables 5.1, 5.2), any fscod; bsid 6 with the Annex D
/// alternate syntax (xbsi1, xbsi2 in place of the time codes).
fn ac3_header(r: &mut Reader<'_>) -> Result<Hdr, FrameError> {
    r.skip(32)?; // syncword, crc1
    let fscod = r.get(2)? as usize;
    if fscod == 3 {
        return Err(FrameError::Invalid("fscod 3 is reserved"));
    }
    r.get(6)?; // frmsizecod
    let bsid = r.get(5)?;
    r.get(3)?; // bsmod
    let acmod = r.get(3)? as u8;
    let mut clev = CLEV[0];
    let mut slev = SLEV[0];
    if acmod & 1 != 0 && acmod != 1 {
        clev = CLEV[r.get(2)? as usize];
    }
    if acmod & 4 != 0 {
        slev = SLEV[r.get(2)? as usize];
    }
    if acmod == 2 {
        r.get(2)?; // dsurmod
    }
    let lfeon = r.flag()?;
    r.get(5)?; // dialnorm
    let mut compr = [None, None];
    if r.flag()? {
        compr[0] = Some(r.get(8)? as u8);
    }
    if r.flag()? {
        r.get(8)?; // langcod
    }
    if r.flag()? {
        r.get(7)?; // mixlevel, roomtyp
    }
    if acmod == 0 {
        r.get(5)?; // dialnorm2
        if r.flag()? {
            compr[1] = Some(r.get(8)? as u8);
        }
        if r.flag()? {
            r.get(8)?;
        }
        if r.flag()? {
            r.get(7)?;
        }
    }
    r.get(2)?; // copyrightb, origbs
    if r.flag()? {
        let x = r.get(14)?;
        if bsid == 6 {
            // xbsi1 (Annex D Table D1.1): dmixmod 2, ltrtcmixlev 3, ltrtsurmixlev 3,
            // lorocmixlev 3, lorosurmixlev 3. A decoder making Lo/Ro uses the last two
            // (Annex D §3.1.2).
            if acmod & 1 != 0 && acmod > 2 {
                clev = LORO_CLEV[((x >> 3) & 7) as usize];
            }
            if acmod & 4 != 0 {
                slev = LORO_SLEV[(x & 7) as usize];
            }
        }
    }
    if r.flag()? {
        r.get(14)?; // timecod2 or xbsi2
    }
    if r.flag()? {
        let n = r.get(6)? as usize + 1;
        r.skip(n * 8)?;
    }
    let nf = [2, 1, 2, 3, 3, 4, 4, 5][usize::from(acmod)];
    Ok(Hdr {
        acmod,
        nf,
        lfeon,
        fscod,
        blocks: 6,
        compr,
        pgmscl: [1.0; 2],
        clev,
        slev,
        sample_rate: [48_000, 44_100, 32_000][fscod],
    })
}

/// bsi (by [`eac3p::parse_header`]) and audfrm of an E-AC-3 syncframe.
#[allow(clippy::needless_range_loop, reason = "a block indexes several arrays")]
fn eac3_header(frame: &[u8], r: &mut Reader<'_>) -> Result<(Hdr, AudFrm), FrameError> {
    let head = eac3p::parse_header(frame).map_err(|_| FrameError::Invalid("E-AC-3 bsi"))?;
    let b = head.bsi;
    if b.fscod == 3 {
        return Err(FrameError::Unsupported(
            "E-AC-3 reduced sample rates (fscod 3)",
        ));
    }
    r.seek(head.bits)?;
    let acmod = b.acmod as u8;
    let nf = b.nfchans();
    let blocks = b.blocks();
    let mut af = AudFrm {
        strmtyp0: b.strmtyp == StreamType::Independent,
        ..AudFrm::default()
    };
    let (expstre, ahte) = if b.numblkscod == 3 {
        (r.flag()?, r.flag()?)
    } else {
        (true, false)
    };
    if ahte {
        return Err(FrameError::Unsupported("E-AC-3 adaptive hybrid transform"));
    }
    af.snroffststr = r.get(2)? as u8;
    if af.snroffststr == 3 {
        return Err(FrameError::Invalid("snroffststr 3 is reserved"));
    }
    let transproce = r.flag()?;
    af.blkswe = r.flag()?;
    af.dithflage = r.flag()?;
    af.bamode = r.flag()?;
    af.frmfgaincode = r.flag()?;
    af.dbaflde = r.flag()?;
    af.skipflde = r.flag()?;
    let spxattene = r.flag()?;
    if acmod > 1 {
        af.cplstre[0] = true;
        af.cplinu[0] = r.flag()?;
        for blk in 1..blocks {
            af.cplstre[blk] = r.flag()?;
            af.cplinu[blk] = if af.cplstre[blk] {
                r.flag()?
            } else {
                af.cplinu[blk - 1]
            };
        }
    }
    if expstre {
        for blk in 0..blocks {
            if af.cplinu[blk] {
                af.cplexpstr[blk] = r.get(2)? as u8;
            }
            for s in &mut af.chexpstr[blk][..nf] {
                *s = r.get(2)? as u8;
            }
        }
    } else {
        let code = |s: Option<crate::exponents::ExpStrategy>| s.map_or(0, |s| s.code() as u8);
        if acmod > 1 && af.cplinu.iter().any(|&c| c) {
            let s = eac3p::frame_exponent_strategy(r.get(5)?);
            for blk in 0..blocks {
                af.cplexpstr[blk] = code(s[blk]);
            }
        }
        for ch in 0..nf {
            let s = eac3p::frame_exponent_strategy(r.get(5)?);
            for blk in 0..blocks {
                af.chexpstr[blk][ch] = code(s[blk]);
            }
        }
    }
    if b.lfeon {
        for blk in 0..blocks {
            af.lfeexpstr[blk] = r.flag()?;
        }
    }
    if af.strmtyp0 {
        let convexpstre = b.numblkscod == 3 || r.flag()?;
        if convexpstre {
            r.skip(5 * nf)?;
        }
    }
    if af.snroffststr == 0 {
        af.frmcsnr = r.get(6)? as u8;
        af.frmfsnr = r.get(4)? as u8;
    }
    if transproce {
        for _ in 0..nf {
            if r.flag()? {
                r.skip(18)?; // transprocloc, transproclen: not applied (optional, §E3.7)
            }
        }
    }
    if spxattene {
        for _ in 0..nf {
            if r.flag()? {
                r.skip(5)?;
            }
        }
    }
    if b.numblkscod != 0 && r.flag()? {
        // blkstrtinfo: (blocks − 1)·(4 + ceil(log2(words))) bits (§E2.3.2.27).
        let words = b.frmsiz + 1;
        let log2 = 32 - words.saturating_sub(1).leading_zeros();
        r.skip((blocks - 1) * (4 + log2 as usize))?;
    }
    // Mix levels: lorocmixlev, lorosurmixlev when present (Table E1.2; Annex D §3.1.2), else
    // the intermediate levels, −4.5 dB and −6 dB, that A/52 has a decoder use when the AC-3
    // code gives none (Tables 5.9, 5.10 code 1; §5.4.2.5, §7.8.2). Annex E does not say;
    // FFmpeg's decoder makes the same choice.
    let mut clev = CLEV[1];
    let mut slev = SLEV[1];
    let mut pgmscl = [1.0; 2];
    if let Some(m) = b.mixing {
        if let Some((_, loro)) = m.center {
            clev = LORO_CLEV[(loro & 7) as usize];
        }
        if let Some((_, loro)) = m.surround {
            slev = LORO_SLEV[(loro & 7) as usize];
        }
        pgmscl = [pgmscl_gain(m.pgmscl), pgmscl_gain(m.pgmscl2)];
    }
    let compr = [b.compr.map(|c| c as u8), b.compr2.map(|c| c as u8)];
    Ok((
        Hdr {
            acmod,
            nf,
            lfeon: b.lfeon,
            fscod: b.fscod as usize,
            blocks,
            compr,
            pgmscl,
            clev,
            slev,
            sample_rate: b.sample_rate(),
        },
        af,
    ))
}
