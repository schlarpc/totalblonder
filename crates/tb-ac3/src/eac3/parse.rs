//! A strict E-AC-3 syncframe parser (A/52 Annex E).
//!
//! [`parse_header`] reads syncinfo and bsi of any E-AC-3 syncframe: every field of Table E1.2,
//! for every stream type, sample rate and block count. It never panics and reads at most the
//! bytes it is given: every loop is bounded by a field of a few bits.
//!
//! [`parse_frame`] reads a whole syncframe down to the mantissas, for the subset ATSC allows
//! (A/53 Part 6:2013 §5.1, §7.1.5, §7.2.8) and that needs no tool beyond the AC-3 core:
//! independent or dependent substreams (strmtyp 0 or 1), 48 kHz, six blocks, no adaptive hybrid transform, no coupling or
//! enhanced coupling, no spectral extension, no transient pre-noise processing, no delta bit
//! allocation. Everything else in the syntax is read: both exponent strategy forms, the three
//! SNR offset strategies, the optional block switch, dither, bit allocation, fast gain and skip
//! syntax. It checks the CRC first, with the bitwise LFSR of A/52 §7.10.1. The bit allocation
//! uses [`crate::bitalloc`], as in [`crate::parse`].

use crate::bitalloc::{
    self, DbPerBitCode, FastDecayCode, FastGainCode, FloorCode, Params, SlowDecayCode,
    SlowGainCode, SnrOffset,
};
use crate::bits::BitReader;
use crate::crc;
use crate::exponents::{self, ExpStrategy};
use crate::parse::{Block, ParseError, invalid, read_mantissas};
use crate::tables::{LFE_END_MANT, N_COEFS, SYNCWORD};

/// Stream type, strmtyp (A/52 Table E2.1, p.160).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamType {
    /// `00`: an independent stream or substream.
    Independent,
    /// `01`: a dependent substream, decoded with the independent substream before it.
    Dependent,
    /// `10`: an independent stream converted from AC-3.
    ConvertedFromAc3,
}

impl StreamType {
    /// The 2-bit code.
    pub fn code(self) -> u32 {
        match self {
            StreamType::Independent => 0,
            StreamType::Dependent => 1,
            StreamType::ConvertedFromAc3 => 2,
        }
    }
}

/// The mixing metadata of bsi, when mixmdate is 1 (A/52 Table E1.2, p.140–142).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Mixing {
    /// dmixmod (acmod > 2).
    pub dmixmod: Option<u32>,
    /// ltrtcmixlev and lorocmixlev (three front channels).
    pub center: Option<(u32, u32)>,
    /// ltrtsurmixlev and lorosurmixlev (a surround channel).
    pub surround: Option<(u32, u32)>,
    /// lfemixlevcod, when lfemixlevcode is 1.
    pub lfemixlevcod: Option<u32>,
    /// pgmscl, when pgmscle is 1 (independent streams).
    pub pgmscl: Option<u32>,
    /// pgmscl2, when pgmscl2e is 1 (1+1).
    pub pgmscl2: Option<u32>,
    /// extpgmscl, when extpgmscle is 1.
    pub extpgmscl: Option<u32>,
    /// mixdef (0 when absent).
    pub mixdef: u32,
    /// paninfoe (or paninfo2e) set (1/0 and 1+1 sources).
    pub panning: bool,
    /// frmmixcfginfoe.
    pub frame_mix_config: bool,
}

/// The informational metadata of bsi, when infomdate is 1 (A/52 Table E1.2, p.142–143).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Info {
    /// bsmod.
    pub bsmod: u32,
    /// copyrightb.
    pub copyright: bool,
    /// origbs.
    pub original: bool,
    /// dsurmod (2/0).
    pub dsurmod: Option<u32>,
    /// dheadphonmod (2/0).
    pub dheadphonmod: Option<u32>,
    /// dsurexmod (acmod ≥ 6).
    pub dsurexmod: Option<u32>,
    /// (mixlevel, roomtyp, adconvtyp), when audprodie is 1.
    pub audio_production: Option<(u32, u32, bool)>,
    /// sourcefscod (fscod < 3).
    pub sourcefscod: Option<bool>,
}

/// bsi of an E-AC-3 syncframe (A/52 Table E1.2, p.139–143).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bsi {
    /// strmtyp.
    pub strmtyp: StreamType,
    /// substreamid.
    pub substreamid: u32,
    /// frmsiz: words in the syncframe minus one.
    pub frmsiz: u32,
    /// fscod.
    pub fscod: u32,
    /// fscod2, when fscod is 3.
    pub fscod2: Option<u32>,
    /// numblkscod (3 when fscod is 3).
    pub numblkscod: u32,
    /// acmod.
    pub acmod: u32,
    /// lfeon.
    pub lfeon: bool,
    /// bsid.
    pub bsid: u32,
    /// dialnorm.
    pub dialnorm: u32,
    /// compr, when compre is 1.
    pub compr: Option<u32>,
    /// dialnorm2 (1+1).
    pub dialnorm2: Option<u32>,
    /// compr2, when compr2e is 1 (1+1).
    pub compr2: Option<u32>,
    /// chanmap, when chanmape is 1 (dependent substreams).
    pub chanmap: Option<u32>,
    /// Mixing metadata, when mixmdate is 1.
    pub mixing: Option<Mixing>,
    /// Informational metadata, when infomdate is 1.
    pub info: Option<Info>,
    /// convsync (independent streams of fewer than six blocks).
    pub convsync: Option<bool>,
    /// frmsizecod of the original AC-3 frame (strmtyp 2, when blkid is 1).
    pub frmsizecod: Option<u32>,
    /// Bytes of addbsi.
    pub addbsi_bytes: usize,
}

impl Bsi {
    /// Syncframe length in bytes (A/52 §E2.3.1.3, p.161).
    pub fn frame_bytes(&self) -> usize {
        (self.frmsiz as usize + 1) * 2
    }

    /// Sample rate in Hz (A/52 Tables E2.2, E2.3, p.161).
    pub fn sample_rate(&self) -> u32 {
        match (self.fscod, self.fscod2) {
            (0, _) => 48_000,
            (1, _) => 44_100,
            (2, _) => 32_000,
            (_, Some(0)) => 24_000,
            (_, Some(1)) => 22_050,
            _ => 16_000,
        }
    }

    /// Audio blocks per syncframe (A/52 Table E2.4, p.161).
    pub fn blocks(&self) -> usize {
        [1, 2, 3, 6][self.numblkscod as usize & 3]
    }

    /// Bit rate in bit/s: the frame's bits over its duration of `256 × blocks` samples.
    pub fn bit_rate(&self) -> u32 {
        let bits = self.frame_bytes() as u64 * 8;
        (bits * u64::from(self.sample_rate()) / (256 * self.blocks() as u64)) as u32
    }

    /// nfchans (A/52 Table 5.8, p.39).
    pub fn nfchans(&self) -> usize {
        [2, 1, 2, 3, 3, 4, 4, 5][self.acmod as usize & 7]
    }

    /// nfchans plus LFE.
    pub fn channels(&self) -> usize {
        self.nfchans() + usize::from(self.lfeon)
    }
}

/// syncinfo and bsi of a syncframe, and where the bsi ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// bsi.
    pub bsi: Bsi,
    /// Bit position of audfrm.
    pub bits: usize,
}

fn opt(r: &mut BitReader<'_>, n: u32) -> Result<Option<u32>, ParseError> {
    Ok(if r.flag()? { Some(r.get(n)?) } else { None })
}

/// Parses syncinfo and bsi. Does not check the CRC or the length. Fails on a syncword other than
/// 0x0B77, strmtyp 3 and fscod2 3 (reserved), and a bsid that is not 11..=16 (A/52 §E2.3.1.6:
/// the values an E-AC-3 decoder decodes with this syntax).
pub fn parse_header(frame: &[u8]) -> Result<Header, ParseError> {
    let mut r = BitReader::new(frame);
    if r.get(16)? != u32::from(SYNCWORD) {
        return Err(ParseError::NoSync);
    }
    let strmtyp = match r.get(2)? {
        0 => StreamType::Independent,
        1 => StreamType::Dependent,
        2 => StreamType::ConvertedFromAc3,
        _ => return Err(invalid(6, "strmtyp 3 is reserved")),
    };
    let substreamid = r.get(3)?;
    let frmsiz = r.get(11)?;
    let fscod = r.get(2)?;
    let (fscod2, numblkscod) = if fscod == 3 {
        let f2 = r.get(2)?;
        if f2 == 3 {
            return Err(invalid(6, "fscod2 3 is reserved"));
        }
        (Some(f2), 3)
    } else {
        (None, r.get(2)?)
    };
    let acmod = r.get(3)?;
    let lfeon = r.flag()?;
    let bsid = r.get(5)?;
    if !(11..=16).contains(&bsid) {
        return Err(invalid(6, "bsid is not 11..=16"));
    }
    let dialnorm = r.get(5)?;
    let compr = opt(&mut r, 8)?;
    let (dialnorm2, compr2) = if acmod == 0 {
        (Some(r.get(5)?), opt(&mut r, 8)?)
    } else {
        (None, None)
    };
    let chanmap = if strmtyp == StreamType::Dependent {
        opt(&mut r, 16)?
    } else {
        None
    };
    let mixing = if r.flag()? {
        let mut m = Mixing::default();
        if acmod > 2 {
            m.dmixmod = Some(r.get(2)?);
        }
        if acmod & 1 != 0 && acmod > 2 {
            m.center = Some((r.get(3)?, r.get(3)?));
        }
        if acmod & 4 != 0 {
            m.surround = Some((r.get(3)?, r.get(3)?));
        }
        if lfeon {
            m.lfemixlevcod = opt(&mut r, 5)?;
        }
        if strmtyp == StreamType::Independent {
            m.pgmscl = opt(&mut r, 6)?;
            if acmod == 0 {
                m.pgmscl2 = opt(&mut r, 6)?;
            }
            m.extpgmscl = opt(&mut r, 6)?;
            m.mixdef = r.get(2)?;
            match m.mixdef {
                1 => r.skip(5)?,  // premixcmpsel, drcsrc, premixcmpscl
                2 => r.skip(12)?, // mixdata
                3 => {
                    // mixdeflen, then 8·(mixdeflen + 2) bits of mixing data with their fill
                    // (Table E1.2, p.141–142).
                    let len = r.get(5)? as usize;
                    r.skip((len + 2) * 8)?;
                }
                _ => {}
            }
            if acmod < 2 {
                if r.flag()? {
                    m.panning = true;
                    r.skip(14)?; // panmean, paninfo
                }
                if acmod == 0 && r.flag()? {
                    m.panning = true;
                    r.skip(14)?; // panmean2, paninfo2
                }
            }
            m.frame_mix_config = r.flag()?;
            if m.frame_mix_config {
                if numblkscod == 0 {
                    r.skip(5)?;
                } else {
                    for _ in 0..[1, 2, 3, 6][numblkscod as usize & 3] {
                        if r.flag()? {
                            r.skip(5)?; // blkmixcfginfo
                        }
                    }
                }
            }
        }
        Some(m)
    } else {
        None
    };
    let info = if r.flag()? {
        let bsmod = r.get(3)?;
        let copyright = r.flag()?;
        let original = r.flag()?;
        let (dsurmod, dheadphonmod) = if acmod == 2 {
            (Some(r.get(2)?), Some(r.get(2)?))
        } else {
            (None, None)
        };
        let dsurexmod = if acmod >= 6 { Some(r.get(2)?) } else { None };
        let audio_production = if r.flag()? {
            Some((r.get(5)?, r.get(2)?, r.flag()?))
        } else {
            None
        };
        if acmod == 0 && r.flag()? {
            r.skip(8)?; // mixlevel2, roomtyp2, adconvtyp2
        }
        let sourcefscod = if fscod < 3 { Some(r.flag()?) } else { None };
        Some(Info {
            bsmod,
            copyright,
            original,
            dsurmod,
            dheadphonmod,
            dsurexmod,
            audio_production,
            sourcefscod,
        })
    } else {
        None
    };
    let convsync = if strmtyp == StreamType::Independent && numblkscod != 3 {
        Some(r.flag()?)
    } else {
        None
    };
    let frmsizecod = if strmtyp == StreamType::ConvertedFromAc3 {
        let blkid = numblkscod == 3 || r.flag()?;
        if blkid { Some(r.get(6)?) } else { None }
    } else {
        None
    };
    let addbsi_bytes = if r.flag()? {
        let n = r.get(6)? as usize + 1;
        r.skip(n * 8)?;
        n
    } else {
        0
    };
    Ok(Header {
        bsi: Bsi {
            strmtyp,
            substreamid,
            frmsiz,
            fscod,
            fscod2,
            numblkscod,
            acmod,
            lfeon,
            bsid,
            dialnorm,
            compr,
            dialnorm2,
            compr2,
            chanmap,
            mixing,
            info,
            convsync,
            frmsizecod,
            addbsi_bytes,
        },
        bits: r.position(),
    })
}

/// Checks the length and the CRC of a syncframe: the register of the decoder's LFSR over the
/// frame after the syncword ends at zero (A/52 §E3.2, p.184; §7.10.1, p.103–104).
pub fn check_crc(frame: &[u8]) -> Result<(), ParseError> {
    let h = parse_header(frame)?;
    let expected = h.bsi.frame_bytes();
    if frame.len() != expected {
        return Err(ParseError::Length {
            expected,
            got: frame.len(),
        });
    }
    match frame.get(2..) {
        Some(rest) if crc::lfsr_register(rest) == 0 => Ok(()),
        _ => Err(ParseError::Crc2),
    }
}

/// The channel exponent strategies of the six blocks that a frame-based strategy code means
/// (A/52 Table E2.10, p.174): bit 4 of the code is block 1, bit 0 block 5; a block whose bit is
/// set has new exponents, and a set used by one block is D45, by two or three D25, by four or
/// more D15. `None` marks reuse.
pub fn frame_exponent_strategy(code: u32) -> [Option<ExpStrategy>; 6] {
    let mut new = [true; 6];
    for (b, n) in new.iter_mut().enumerate().skip(1) {
        *n = code >> (5 - b) & 1 == 1;
    }
    let mut out = [None; 6];
    let mut b = 0;
    while b < 6 {
        let mut e = b + 1;
        while e < 6 && !new[e] {
            e += 1;
        }
        out[b] = Some(match e - b {
            1 => ExpStrategy::D45,
            2 | 3 => ExpStrategy::D25,
            _ => ExpStrategy::D15,
        });
        b = e;
    }
    out
}

/// The audfrm fields that shape the audio blocks (A/52 Table E1.3, p.144–147).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFrame {
    /// expstre.
    pub expstre: bool,
    /// snroffststr.
    pub snroffststr: u32,
    /// blkswe.
    pub blkswe: bool,
    /// dithflage.
    pub dithflage: bool,
    /// bamode.
    pub bamode: bool,
    /// frmfgaincode.
    pub frmfgaincode: bool,
    /// dbaflde.
    pub dbaflde: bool,
    /// skipflde.
    pub skipflde: bool,
    /// convexpstr per full-bandwidth channel, when present.
    pub convexpstr: Option<[u32; 5]>,
    /// frmcsnroffst and frmfsnroffst (snroffststr 0).
    pub frame_snr: Option<SnrOffset>,
}

/// A syncframe, parsed to the end.
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    /// syncinfo and bsi.
    pub header: Header,
    /// audfrm.
    pub audfrm: AudioFrame,
    /// The six audio blocks.
    pub blocks: Vec<Block>,
    /// Bits of aux data (filler and user data).
    pub aux_bits: usize,
    /// auxdatal if auxdatae is set.
    pub auxdatal: Option<u32>,
    /// encinfo.
    pub encinfo: bool,
}

/// Parses a whole syncframe: CRC, header, audfrm, six audio blocks with their mantissas, aux and
/// errorcheck. See the module documentation for the subset.
pub fn parse_frame(frame: &[u8]) -> Result<Frame, ParseError> {
    check_crc(frame)?;
    let header = parse_header(frame)?;
    let bsi = header.bsi;
    let unsupported = |what| Err(invalid(6, what));
    if bsi.strmtyp == StreamType::ConvertedFromAc3 {
        return unsupported("strmtyp 2 (converted from AC-3) is not supported");
    }
    let independent = bsi.strmtyp == StreamType::Independent;
    if bsi.fscod != 0 {
        return Err(ParseError::SampleRate(bsi.fscod));
    }
    if bsi.numblkscod != 3 {
        return unsupported("only six blocks per syncframe are supported");
    }
    if bsi.acmod == 0 {
        return unsupported("1+1 mode is not supported");
    }
    let nf = bsi.nfchans();
    let nch = bsi.channels();
    let mut r = BitReader::new(frame);
    r.skip(header.bits)?;

    // audfrm.
    let expstre = r.flag()?;
    if r.flag()? {
        return unsupported("adaptive hybrid transform is not supported");
    }
    let snroffststr = r.get(2)?;
    if snroffststr == 3 {
        return Err(invalid(6, "snroffststr 3 is reserved"));
    }
    if r.flag()? {
        return unsupported("transient pre-noise processing is not supported");
    }
    let blkswe = r.flag()?;
    let dithflage = r.flag()?;
    let bamode = r.flag()?;
    let frmfgaincode = r.flag()?;
    let dbaflde = r.flag()?;
    let skipflde = r.flag()?;
    if r.flag()? {
        return unsupported("spectral extension attenuation is not supported");
    }
    if bsi.acmod > 1 {
        let mut cplinu = r.flag()?;
        for _ in 1..6 {
            if r.flag()? {
                cplinu |= r.flag()?;
            }
        }
        if cplinu {
            return unsupported("coupling is not supported");
        }
    }
    // Strategies: chexpstr per block and channel, then lfeexpstr (Table E1.3).
    let mut expstr = [[0u32; 6]; 6];
    if expstre {
        for blk_str in &mut expstr {
            for s in blk_str.iter_mut().take(nf) {
                *s = r.get(2)?;
            }
        }
    } else {
        for ch in 0..nf {
            let s = frame_exponent_strategy(r.get(5)?);
            for (blk_str, st) in expstr.iter_mut().zip(s) {
                blk_str[ch] = st.map_or(0, ExpStrategy::code);
            }
        }
    }
    if bsi.lfeon {
        for blk_str in &mut expstr {
            blk_str[nf] = r.get(1)?;
        }
    }
    // strmtyp 0 with six blocks: convexpstre is implied 1; other strmtyp have no convexpstr.
    let convexpstr = if independent {
        let mut conv = [0u32; 5];
        for c in conv.iter_mut().take(nf) {
            *c = r.get(5)?;
        }
        Some(conv)
    } else {
        None
    };
    let frame_snr = if snroffststr == 0 {
        Some(SnrOffset {
            coarse: r.get(6)? as u8,
            fine: r.get(4)? as u8,
        })
    } else {
        None
    };
    if r.flag()? {
        // blkstrtinfo: (blocks − 1)·(4 + ceil(log2(words))) bits (§E2.3.2.27, p.175).
        let words = bsi.frmsiz + 1;
        let log2 = 32 - (words - 1).leading_zeros();
        r.skip(5 * (4 + log2 as usize))?;
    }
    let audfrm = AudioFrame {
        expstre,
        snroffststr,
        blkswe,
        dithflage,
        bamode,
        frmfgaincode,
        dbaflde,
        skipflde,
        convexpstr,
        frame_snr,
    };

    let mut exps = vec![[0u8; N_COEFS]; nch];
    let mut bap = vec![[0u8; N_COEFS]; nch];
    let mut end = vec![0usize; nch];
    if bsi.lfeon {
        end[nf] = LFE_END_MANT;
    }
    let mut params = if bamode {
        None
    } else {
        Some(Params::EAC3_DEFAULT)
    };
    let mut csnr = frame_snr.map_or(0, |s| s.coarse);
    let mut fsnr = vec![frame_snr.map_or(0, |s| s.fine); nch];
    let mut rematflg = [false; 4];
    let mut blocks = Vec::with_capacity(6);
    let mut blksw = vec![false; nf];
    for (blk, blk_expstr) in expstr.iter().enumerate() {
        let start_bit = r.position();
        if blkswe {
            for s in &mut blksw {
                *s = r.flag()?;
            }
        } else {
            blksw.fill(false);
        }
        let dithflag: Vec<bool> = if dithflage {
            (0..nf).map(|_| r.flag()).collect::<Result<_, _>>()?
        } else {
            vec![true; nf]
        };
        if r.flag()? {
            r.get(8)?; // dynrng
        }
        let spxstre = blk == 0 || r.flag()?;
        if spxstre && r.flag()? {
            return Err(invalid(blk, "spectral extension is not supported"));
        }
        if bsi.acmod == 2 {
            let rematstr = blk == 0 || r.flag()?;
            if rematstr {
                // nrematbd = 4 without coupling or spectral extension (§E3.3.2, p.185).
                for f in &mut rematflg {
                    *f = r.flag()?;
                }
            }
        }
        let blk_expstr = &blk_expstr[..nch];
        if blk == 0 && blk_expstr.contains(&0) {
            return Err(invalid(blk, "exponent reuse in block 0"));
        }
        for ch in 0..nf {
            if blk_expstr[ch] != 0 {
                let bw = r.get(6)?;
                if bw > 60 {
                    return Err(invalid(blk, "chbwcod above 60"));
                }
                end[ch] = (bw as usize + 12) * 3 + 37;
            }
        }
        let mut groups = [0u8; 84];
        for ch in 0..nch {
            let is_lfe = ch == nf;
            let st = if is_lfe {
                (blk_expstr[ch] != 0).then_some(ExpStrategy::D15)
            } else {
                ExpStrategy::from_code(blk_expstr[ch])
            };
            if let Some(st) = st {
                let abs = r.get(4)? as u8;
                let n = exponents::n_groups(end[ch], st);
                for g in &mut groups[..n] {
                    *g = r.get(7)? as u8;
                }
                if exponents::decode(abs, &groups[..n], st, &mut exps[ch]).is_none() {
                    return Err(invalid(blk, "exponent out of range"));
                }
                if !is_lfe {
                    r.get(2)?; // gainrng
                }
            }
        }
        if bamode && r.flag()? {
            let bad = || invalid(blk, "bit allocation code");
            params = Some(Params {
                sdcycod: SlowDecayCode::new(r.get(2)? as u8).ok_or_else(bad)?,
                fdcycod: FastDecayCode::new(r.get(2)? as u8).ok_or_else(bad)?,
                sgaincod: SlowGainCode::new(r.get(2)? as u8).ok_or_else(bad)?,
                dbpbcod: DbPerBitCode::new(r.get(2)? as u8).ok_or_else(bad)?,
                floorcod: FloorCode::new(r.get(3)? as u8).ok_or_else(bad)?,
            });
        }
        let mut block_snr = (blk == 0).then_some(frame_snr).flatten();
        if snroffststr != 0 {
            // snroffste is implied in block 0 (Table E1.4, p.155).
            if blk == 0 || r.flag()? {
                csnr = r.get(6)? as u8;
                if snroffststr == 1 {
                    fsnr.fill(r.get(4)? as u8);
                } else {
                    for f in &mut fsnr {
                        *f = r.get(4)? as u8;
                    }
                }
                block_snr = Some(SnrOffset {
                    coarse: csnr,
                    fine: fsnr[0],
                });
            }
        }
        let mut fgain = vec![4u8; nch];
        if frmfgaincode && r.flag()? {
            for g in &mut fgain {
                *g = r.get(3)? as u8;
            }
        }
        if independent && r.flag()? {
            r.get(10)?; // convsnroffst (strmtyp 0 only, Table E1.4)
        }
        if dbaflde && r.flag()? {
            return Err(invalid(blk, "delta bit allocation is not supported"));
        }
        let skip = if skipflde && r.flag()? {
            let n = r.get(9)?;
            r.skip(n as usize * 8)?;
            Some(n)
        } else {
            None
        };
        let Some(p) = params else {
            return Err(invalid(blk, "bit allocation parameters missing"));
        };
        let zero = csnr == 0 && fsnr.iter().all(|&f| f == 0);
        for ch in 0..nch {
            let Some(fg) = FastGainCode::new(fgain[ch]) else {
                return Err(invalid(blk, "fast gain code"));
            };
            let snr = SnrOffset {
                coarse: csnr,
                fine: fsnr[ch],
            };
            bitalloc::decoder_bap(&exps[ch], end[ch], &p, fg, snr, zero, &mut bap[ch]);
        }
        let mantissa_bit = r.position();
        let coefs = read_mantissas(&mut r, &exps, &bap, &end, blk)?;
        let end_bit = r.position();
        blocks.push(Block {
            start_bit,
            mantissa_bit,
            end_bit,
            blksw: blksw.clone(),
            dithflag,
            expstr: blk_expstr.to_vec(),
            rematflg,
            snr: block_snr,
            skip,
            coefs,
            exps: exps.clone(),
            bap: bap.clone(),
            end: end.clone(),
        });
    }
    let frame_bits = frame.len() * 8;
    let used = r.position();
    if used + 18 > frame_bits {
        return Err(invalid(6, "audio blocks run into the errorcheck"));
    }
    let mut tail = BitReader::new(frame);
    tail.skip(frame_bits - 18)?;
    let auxdatae = tail.flag()?;
    let encinfo = tail.flag()?;
    let auxdatal = if auxdatae {
        if used + 18 + 14 > frame_bits {
            return Err(invalid(6, "auxdatal runs into the audio blocks"));
        }
        let mut l = BitReader::new(frame);
        l.skip(frame_bits - 18 - 14)?;
        Some(l.get(14)?)
    } else {
        None
    };
    let aux_bits = (frame_bits - 18 - auxdatal.map_or(0, |_| 14)).saturating_sub(used);
    Ok(Frame {
        header,
        audfrm,
        blocks,
        aux_bits,
        auxdatal,
        encinfo,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Table E2.10 (A/52 p.174) as `pdftotext -layout` prints it, rows 0–31.
    const TABLE_E2_10: [&str; 32] = [
        "D15 R R R R R",
        "D15 R R R R D45",
        "D15 R R R D25 R",
        "D15 R R R D45 D45",
        "D25 R R D25 R R",
        "D25 R R D25 R D45",
        "D25 R R D45 D25 R",
        "D25 R R D45 D45 D45",
        "D25 R D15 R R R",
        "D25 R D25 R R D45",
        "D25 R D25 R D25 R",
        "D25 R D25 R D45 D45",
        "D25 R D45 D25 R R",
        "D25 R D45 D25 R D45",
        "D25 R D45 D45 D25 R",
        "D25 R D45 D45 D45 D45",
        "D45 D15 R R R R",
        "D45 D15 R R R D45",
        "D45 D25 R R D25 R",
        "D45 D25 R R D45 D45",
        "D45 D25 R D25 R R",
        "D45 D25 R D25 R D45",
        "D45 D25 R D45 D25 R",
        "D45 D25 R D45 D45 D45",
        "D45 D45 D15 R R R",
        "D45 D45 D25 R R D45",
        "D45 D45 D25 R D25 R",
        "D45 D45 D25 R D45 D45",
        "D45 D45 D45 D25 R R",
        "D45 D45 D45 D25 R D45",
        "D45 D45 D45 D45 D25 R",
        "D45 D45 D45 D45 D45 D45",
    ];

    #[test]
    fn frame_exponent_strategies_match_table_e2_10() {
        for (code, row) in TABLE_E2_10.iter().enumerate() {
            let got: Vec<&str> = frame_exponent_strategy(code as u32)
                .iter()
                .map(|s| match s {
                    None => "R",
                    Some(ExpStrategy::D15) => "D15",
                    Some(ExpStrategy::D25) => "D25",
                    Some(ExpStrategy::D45) => "D45",
                })
                .collect();
            assert_eq!(got.join(" "), *row, "row {code}");
            // The encoder's convexpstr is the inverse on the reuse pattern.
            let strategy: [crate::exponents::ChannelStrategy; 6] =
                std::array::from_fn(|b| match frame_exponent_strategy(code as u32)[b] {
                    None => crate::exponents::ChannelStrategy::Reuse,
                    Some(s) => crate::exponents::ChannelStrategy::New(s),
                });
            assert_eq!(super::super::syntax::convexpstr(&strategy), code as u32);
        }
    }

    #[test]
    fn header_rejects_reserved_values_without_panicking() {
        assert!(matches!(parse_header(&[]), Err(ParseError::OutOfData(_))));
        assert!(matches!(
            parse_header(&[0x0B, 0x78, 0, 0, 0, 0]),
            Err(ParseError::NoSync)
        ));
        // strmtyp 3.
        assert!(parse_header(&[0x0B, 0x77, 0xC0, 0, 0, 0x80]).is_err());
    }
}
