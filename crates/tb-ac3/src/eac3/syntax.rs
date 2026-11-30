//! The E-AC-3 syncframe syntax: syncinfo, bsi, audfrm, audblk, auxdata, errorcheck (A/52
//! Annex E, Tables E1.1–E1.6, p.139–159), written over any [`BitSink`].
//!
//! What this encoder sends (fields not listed are absent because a flag before them is 0):
//!
//! | Element | Value |
//! |---|---|
//! | strmtyp / substreamid | 0 / 0: independent substream 0 (A/53 Part 6 §7.1.5); 1 / 0 for the dependent substream of 7.1 (§7.2.8.2) |
//! | frmsiz | words − 1 |
//! | fscod / numblkscod | 0 (48 kHz) / 3 (six blocks) (A/53 Part 6 §5.1) |
//! | bsid | 16 |
//! | compre | 0; in a dependent substream 1 with compr 0 (0 dB), as the last dependent substream of a program must send it (A/52 §E3.8.5, p.229) |
//! | chanmape / chanmap | dependent substream only: 1 / the configuration's chanmap (A/52 §E2.3.1.7–8) |
//! | mixmdate | 0 in a dependent substream (its program's levels are in independent substream 0); 1 when acmod > 2: dmixmod 0, the center and surround levels as both Lt/Rt and Lo/Ro levels, lfemixlevcode 0, pgmscle 0, extpgmscle 0, mixdef 0, frmmixcfginfoe 0; else 0 |
//! | infomdate | 0 in a dependent substream; 1: bsmod, copyrightb, origbs, dsurmod and dheadphonmod 0 (2/0), dsurexmod 0 (acmod ≥ 6), audprodie (mixlevel, roomtyp, adconvtyp 0), sourcefscod 0 |
//! | addbsie | 0 |
//! | expstre / ahte | 1 / 0: exponent strategies per block, no adaptive hybrid transform |
//! | snroffststr | 0: one coarse and one fine offset (frmcsnroffst, frmfsnroffst) for every channel of every block |
//! | transproce, frmfgaincode, dbaflde, skipflde, spxattene | 0 |
//! | blkswe | 1 when block switching is on, else 0 |
//! | dithflage / bamode | 1 / 1 |
//! | cplinu (block 0), cplstre (blocks 1–5) | 0: no coupling |
//! | convexpstr | independent substream only: the Table E2.10 row with the same reuse pattern (see [`convexpstr`]) |
//! | blkstrtinfoe | 0 |
//! | spxinu (block 0), spxstre (blocks 1–5) | 0: no spectral extension |
//! | dynrnge | 0 |
//! | rematstr | 2/0 only; implied in block 0, sent in blocks 1–5 |
//! | baie | 1 in block 0 only |
//! | convsnroffste | 0 (independent substream only) |
//! | auxdatae | 0: the aux bits are zero filler |
//! | encinfo | 0, or 1 if crc2 would otherwise equal the syncword |

use super::{Eac3Config, Role};
use crate::bitalloc::Params;
use crate::bits::BitSink;
use crate::config::{CenterMixLevel, SurroundMixLevel};
use crate::exponents::ChannelStrategy;
use crate::syntax::{BlockSide, Layout, TRAILER_BITS, write_exponents};
use crate::tables::{N_COEFS, SYNCWORD};

/// The 3-bit Lt/Rt and Lo/Ro center mix level code of an AC-3 cmixlev value (A/52 Tables D2.3,
/// D2.5, p.133–134).
pub fn center_mix_code(c: CenterMixLevel) -> u32 {
    match c {
        CenterMixLevel::Minus3Db => 4,
        CenterMixLevel::Minus4_5Db => 5,
        CenterMixLevel::Minus6Db => 6,
    }
}

/// The 3-bit Lt/Rt and Lo/Ro surround mix level code of an AC-3 surmixlev value (A/52 Tables
/// D2.4, D2.6, p.134–135).
pub fn surround_mix_code(s: SurroundMixLevel) -> u32 {
    match s {
        SurroundMixLevel::Minus3Db => 4,
        SurroundMixLevel::Minus6Db => 6,
        SurroundMixLevel::Zero => 7,
    }
}

/// convexpstr of a channel: the row of Table E2.10 (A/52 p.174) whose blocks with new exponents
/// are the blocks where `strategy` has new exponents. The rows are the 32 subsets of blocks 1–5
/// (block 0 always has new exponents): bit 4 of the row is block 1, bit 0 is block 5, and each
/// row codes a set used by one block as D45, two or three as D25, four or more as D15. The
/// encoder chooses its strategies by the same rule (`exponents::choose`), so the row is exact
/// except under the fallback plans, which send D45 where the row says D25 or D15.
pub fn convexpstr(strategy: &[ChannelStrategy; 6]) -> u32 {
    (1..6).fold(0, |acc, b| {
        (acc << 1) | u32::from(strategy[b] != ChannelStrategy::Reuse)
    })
}

/// syncinfo, bsi and audfrm (A/52 Tables E1.1–E1.3, p.139–147). `sides` are the six blocks'
/// side information: audfrm carries their exponent strategies, and the SNR offset of block 0,
/// which must be the offset of every block.
pub fn write_header<S: BitSink>(cfg: &Eac3Config, sides: &[BlockSide; 6], s: &mut S) {
    let mode = cfg.coding_mode();
    let acmod = mode.acmod();
    let lfe = cfg.lfe();
    let settings = cfg.settings();
    let role = cfg.role();
    let independent = role == Role::Independent;
    // syncinfo (Table E1.1).
    s.put(16, u32::from(SYNCWORD));
    // bsi (Table E1.2).
    s.put(2, u32::from(!independent)); // strmtyp: 0 independent, 1 dependent
    s.put(3, 0); // substreamid
    s.put(11, cfg.bit_rate().frmsiz());
    s.put(2, cfg.sample_rate().fscod());
    s.put(2, 3); // numblkscod: six blocks
    s.put(3, acmod);
    s.put(1, u32::from(lfe));
    s.put(5, u32::from(super::EAC3_BSID));
    s.put(5, cfg.dialnorm().code());
    match role {
        Role::Independent => s.put(1, 0), // compre
        Role::Dependent { chanmap } => {
            s.put(1, 1); // compre: the last dependent substream sends compr (§E3.8.5)
            s.put(8, 0); // compr: X = 0, Y = 0, (0 + 1)·6.02 − 6.02 = 0 dB (Table 7.30)
            // acmod 0 (1+1) is not offered.
            s.put(1, 1); // chanmape
            s.put(16, u32::from(chanmap));
        }
    }
    let mix =
        independent && (mode.center_mix_level().is_some() || mode.surround_mix_level().is_some());
    s.put(1, u32::from(mix)); // mixmdate
    if mix {
        s.put(2, 0); // dmixmod: not indicated (Table D2.2)
        if let Some(c) = mode.center_mix_level() {
            s.put(3, center_mix_code(c)); // ltrtcmixlev
            s.put(3, center_mix_code(c)); // lorocmixlev
        }
        if let Some(sm) = mode.surround_mix_level() {
            s.put(3, surround_mix_code(sm)); // ltrtsurmixlev
            s.put(3, surround_mix_code(sm)); // lorosurmixlev
        }
        if lfe {
            s.put(1, 0); // lfemixlevcode
        }
        s.put(1, 0); // pgmscle
        s.put(1, 0); // extpgmscle
        s.put(2, 0); // mixdef
        // acmod > 2 here, so no paninfoe.
        s.put(1, 0); // frmmixcfginfoe
    }
    if !independent {
        s.put(1, 0); // infomdate
        s.put(1, 0); // addbsie
        write_audfrm(cfg, sides, s);
        return;
    }
    s.put(1, 1); // infomdate
    s.put(3, cfg.bitstream_mode().code());
    s.put(1, u32::from(settings.copyright));
    s.put(1, u32::from(settings.original));
    if let Some(d) = mode.dolby_surround() {
        s.put(2, d.code()); // dsurmod
        s.put(2, 0); // dheadphonmod: not indicated (Table D2.8)
    }
    if acmod >= 6 {
        s.put(2, 0); // dsurexmod: not indicated (Table D2.7)
    }
    match settings.audio_production {
        Some(p) => {
            s.put(1, 1);
            s.put(5, p.mix_level.code());
            s.put(2, p.room_type.code());
            s.put(1, 0); // adconvtyp: standard (Table D2.9)
        }
        None => s.put(1, 0),
    }
    s.put(1, 0); // sourcefscod (fscod < 3)
    // numblkscod 3: no convsync. strmtyp 0: no blkid.
    s.put(1, 0); // addbsie
    write_audfrm(cfg, sides, s);
}

/// audfrm (A/52 Table E1.3, p.144–147).
fn write_audfrm<S: BitSink>(cfg: &Eac3Config, sides: &[BlockSide; 6], s: &mut S) {
    let acmod = cfg.coding_mode().acmod();
    let nf = cfg.nfchans();
    let lfe = cfg.lfe();
    let settings = cfg.settings();
    s.put(1, 1); // expstre
    s.put(1, 0); // ahte
    // snroffststr 0 (strategy 1, Table E2.9): one offset for the whole frame. Strategies 2 and
    // 3 are not used: FFmpeg's decoder reads their snroffste flag in block 0 only, against
    // Table E1.4, which implies it in block 0 and sends it in blocks 1–5. Without the 5/8 rule
    // of AC-3, one offset per frame costs almost nothing.
    s.put(2, 0); // snroffststr
    s.put(1, 0); // transproce
    s.put(1, u32::from(settings.block_switching)); // blkswe
    s.put(1, 1); // dithflage
    s.put(1, 1); // bamode
    s.put(1, 0); // frmfgaincode
    s.put(1, 0); // dbaflde
    s.put(1, 0); // skipflde
    s.put(1, 0); // spxattene
    if acmod > 1 {
        s.put(1, 0); // cplinu[0]
        for _ in 1..6 {
            s.put(1, 0); // cplstre[blk]
        }
    }
    for side in sides {
        for ch in 0..nf {
            s.put(2, side.strategy[ch].code()); // chexpstr[blk][ch]
        }
    }
    if lfe {
        for side in sides {
            let new = matches!(side.strategy[nf], ChannelStrategy::New(_));
            s.put(1, u32::from(new)); // lfeexpstr[blk]
        }
    }
    // strmtyp 0 with numblkscod 3: convexpstre is implied 1. Other strmtyp: no convexpstr.
    if cfg.role() == Role::Independent {
        for ch in 0..nf {
            let strategy: [ChannelStrategy; 6] = std::array::from_fn(|b| sides[b].strategy[ch]);
            s.put(5, convexpstr(&strategy));
        }
    }
    // ahte 0: no AHT fields.
    let snr = sides[0].snr.unwrap_or_default();
    s.put(6, u32::from(snr.coarse)); // frmcsnroffst
    s.put(4, u32::from(snr.fine)); // frmfsnroffst
    // transproce 0, spxattene 0: nothing.
    s.put(1, 0); // blkstrtinfoe
}

/// The side information of audio block `blk` (A/52 Table E1.4, p.147–157) up to the
/// mantissas.
pub fn write_block_side<S: BitSink>(
    cfg: &Eac3Config,
    blk: usize,
    side: &BlockSide,
    params: &Params,
    exps: &[[u8; N_COEFS]],
    s: &mut S,
) {
    let nf = cfg.nfchans();
    let acmod = cfg.coding_mode().acmod();
    if cfg.settings().block_switching {
        for ch in 0..nf {
            s.put(1, u32::from(side.blksw[ch]));
        }
    }
    for ch in 0..nf {
        s.put(1, u32::from(side.dithflag[ch]));
    }
    s.put(1, 0); // dynrnge
    // Spectral extension: spxstre is implied in block 0, which says spxinu = 0.
    if blk == 0 {
        s.put(1, 0); // spxinu
    } else {
        s.put(1, 0); // spxstre
    }
    // cplstre and cplinu are in audfrm; with cplinu 0 nothing more follows.
    if acmod == 2 {
        if blk > 0 {
            s.put(1, u32::from(side.rematstr));
        }
        if blk == 0 || side.rematstr {
            // nrematbd = 4 without coupling or spectral extension (§E3.3.2, p.185).
            for f in side.rematflg {
                s.put(1, u32::from(f));
            }
        }
    }
    for ch in 0..nf {
        if side.strategy[ch] != ChannelStrategy::Reuse {
            s.put(6, cfg.bandwidth_code().code()); // chbwcod
        }
    }
    write_exponents(
        nf,
        cfg.lfe(),
        cfg.bandwidth_code().end_mant(),
        side,
        exps,
        s,
    );
    // bamode 1: baie, once per frame in block 0.
    if blk == 0 {
        s.put(1, 1);
        s.put(2, params.sdcycod.code());
        s.put(2, params.fdcycod.code());
        s.put(2, params.sgaincod.code());
        s.put(2, params.dbpbcod.code());
        s.put(3, params.floorcod.code());
    } else {
        s.put(1, 0);
    }
    // snroffststr 0: the offsets are in audfrm. frmfgaincode 0: fgaincod is 4 everywhere, as the encoder assumes.
    if cfg.role() == Role::Independent {
        s.put(1, 0); // convsnroffste (strmtyp 0 only)
    }
    // No coupling leak, dbaflde 0, skipflde 0.
}

/// Places a frame: `header` bits (syncinfo, bsi, audfrm), then per block `side[b]` side bits and
/// `mant[b]` mantissa bits, then the 18 bits of auxdatae and errorcheck. E-AC-3 has no crc1 and
/// no 5/8 rule (§E3.2, p.184), so no skip padding is needed.
pub fn layout(
    header: usize,
    side: &[usize; 6],
    mant: &[usize; 6],
    frame_bits: usize,
) -> Option<Layout> {
    let used = header + side.iter().sum::<usize>() + mant.iter().sum::<usize>();
    if used + TRAILER_BITS > frame_bits {
        return None;
    }
    Some(Layout {
        skip: [None; 6],
        used_bits: used,
        aux_bits: frame_bits - TRAILER_BITS - used,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exponents::ExpStrategy;

    #[test]
    fn convexpstr_rows_of_table_e2_10() {
        use ChannelStrategy::{New, Reuse};
        let d15 = New(ExpStrategy::D15);
        let d25 = New(ExpStrategy::D25);
        let d45 = New(ExpStrategy::D45);
        // Row 0: D15 R R R R R. Row 6: D25 R R D45 D25 R. Row 31: D45 everywhere.
        assert_eq!(convexpstr(&[d15, Reuse, Reuse, Reuse, Reuse, Reuse]), 0);
        assert_eq!(convexpstr(&[d25, Reuse, Reuse, d45, d25, Reuse]), 6);
        assert_eq!(convexpstr(&[d45; 6]), 31);
        assert_eq!(convexpstr(&[d45, d15, Reuse, Reuse, Reuse, Reuse]), 16);
    }

    #[test]
    fn layout_has_no_five_eighths_rule() {
        // Everything in block 5 fits as long as the total fits.
        let l = layout(200, &[100; 6], &[0, 0, 0, 0, 0, 5000], 6144).unwrap();
        assert_eq!(l.skip, [None; 6]);
        assert_eq!(l.aux_bits, 6144 - 18 - 5800);
        assert!(layout(200, &[100; 6], &[0, 0, 0, 0, 0, 5400], 6144).is_none());
    }
}
