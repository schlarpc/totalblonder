//! The decoder's parametric bit allocation in full (A/52 §7.2.2, p.63–70): any sample rate,
//! the coupling channel (start above bin 0, leak initialization) and delta bit allocation.
//!
//! [`crate::bitalloc`] is the encoder's copy, for 48 kHz full-bandwidth and LFE channels
//! without delta bit allocation; this one carries every branch of the standard's pseudo-code.
//! On the subset both handle they compute the same bap (tested below).

use super::FrameError;
use crate::tables::{
    BAND_SIZE, BAND_START, BAP_TAB, DB_PER_BIT, FAST_DECAY, FAST_GAIN, FLOOR, HEARING_THRESHOLD,
    LOG_ADD, MASK_TAB, N_BANDS, N_COEFS, SLOW_DECAY, SLOW_GAIN,
};

/// The frame-wide bit allocation codes (sdcycod, fdcycod, sgaincod, dbpbcod, floorcod; A/52
/// Table 5.3), each already in its table's range by its field width.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct Codes {
    pub sdcycod: u8,
    pub fdcycod: u8,
    pub sgaincod: u8,
    pub dbpbcod: u8,
    pub floorcod: u8,
}

impl Codes {
    /// What E-AC-3 uses when bamode is 0 (A/52 Table E1.4, p.154).
    pub const EAC3_DEFAULT: Codes = Codes {
        sdcycod: 2,
        fdcycod: 1,
        sgaincod: 1,
        dbpbcod: 2,
        floorcod: 7,
    };
}

/// Delta bit allocation of one channel (A/52 §7.2.2.6, p.68–69): `nseg` segments of
/// (offset, length, ba) when in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct Delta {
    pub active: bool,
    pub nseg: usize,
    pub offst: [u8; 8],
    pub len: [u8; 8],
    pub ba: [u8; 8],
}

/// One channel's inputs to §7.2.2.
pub(super) struct Channel<'a> {
    pub exps: &'a [u8; N_COEFS],
    pub start: usize,
    pub end: usize,
    /// fgaincod (the gain is `fastgain[fgaincod]`).
    pub fgaincod: u8,
    /// snroffset = (((csnroffst − 15) << 4) + fsnroffst) << 2.
    pub snroffset: i32,
    /// (cplfleak, cplsleak) for the coupling channel.
    pub leak: Option<(u8, u8)>,
    pub delta: &'a Delta,
}

/// logadd (A/52 §7.2.2.3, p.66).
#[inline]
fn logadd(a: i32, b: i32) -> i32 {
    let c = a - b;
    let address = ((c.abs() >> 1).min(255)) as usize;
    if c >= 0 {
        a + i32::from(LOG_ADD[address])
    } else {
        b + i32::from(LOG_ADD[address])
    }
}

/// calc_lowcomp (A/52 §7.2.2.4, p.67–68), with the stray `;` of the printed text read as the
/// conditional it is meant to be.
#[inline]
fn calc_lowcomp(a: i32, b0: i32, b1: i32, bin: usize) -> i32 {
    if bin < 7 {
        if b0 + 256 == b1 {
            384
        } else if b0 > b1 {
            (a - 64).max(0)
        } else {
            a
        }
    } else if bin < 20 {
        if b0 + 256 == b1 {
            320
        } else if b0 > b1 {
            (a - 64).max(0)
        } else {
            a
        }
    } else {
        (a - 128).max(0)
    }
}

/// §7.2.2.2 to §7.2.2.7 for one channel: `bap[start..end]`. `fscod` is 0, 1 or 2.
pub(super) fn allocate(
    ch: &Channel<'_>,
    codes: &Codes,
    fscod: usize,
    bap: &mut [u8; N_COEFS],
) -> Result<(), FrameError> {
    let (start, end) = (ch.start, ch.end);
    if start >= end || end > N_COEFS {
        return Ok(());
    }
    // 7.2.2.1 Initialization (p.64–65).
    let sdecay = SLOW_DECAY[usize::from(codes.sdcycod & 3)];
    let fdecay = FAST_DECAY[usize::from(codes.fdcycod & 3)];
    let sgain = SLOW_GAIN[usize::from(codes.sgaincod & 3)];
    let dbknee = DB_PER_BIT[usize::from(codes.dbpbcod & 3)];
    let floor = FLOOR[usize::from(codes.floorcod & 7)];
    let fgain = FAST_GAIN[usize::from(ch.fgaincod & 7)];
    let hth = HEARING_THRESHOLD[fscod.min(2)];

    // 7.2.2.2 Exponent mapping into PSD (p.65).
    let mut psd = [0i32; N_COEFS];
    for (p, &e) in psd[start..end].iter_mut().zip(&ch.exps[start..end]) {
        *p = 3072 - (i32::from(e) << 7);
    }

    // 7.2.2.3 PSD integration (p.65–66).
    let mut bndpsd = [0i32; N_BANDS];
    let mut j = start;
    let mut k = usize::from(MASK_TAB[start]);
    loop {
        let lastbin = (usize::from(BAND_START[k]) + usize::from(BAND_SIZE[k])).min(end);
        bndpsd[k] = psd[j];
        j += 1;
        while j < lastbin {
            bndpsd[k] = logadd(bndpsd[k], psd[j]);
            j += 1;
        }
        k += 1;
        if end <= lastbin {
            break;
        }
    }

    // 7.2.2.4 Compute excitation function (p.66–67).
    let bndstrt = usize::from(MASK_TAB[start]);
    let bndend = usize::from(MASK_TAB[end - 1]) + 1;
    let mut excite = [0i32; N_BANDS];
    let mut fastleak = 0i32;
    let mut slowleak = 0i32;
    let begin = if bndstrt == 0 {
        // Full-bandwidth and LFE channels. The LFE channel's last band (bin 6 when bndend is 7)
        // has no band above it for calc_lowcomp.
        let lfe_last = |bin: usize| bndend == 7 && bin == 6;
        let next = |bin: usize| bndpsd.get(bin + 1).copied().unwrap_or(0);
        let mut lowcomp = calc_lowcomp(0, bndpsd[0], next(0), 0);
        excite[0] = bndpsd[0] - fgain - lowcomp;
        lowcomp = calc_lowcomp(lowcomp, bndpsd[1], next(1), 1);
        excite[1] = bndpsd[1] - fgain - lowcomp;
        let mut begin = 7;
        for bin in 2..7 {
            if !lfe_last(bin) {
                lowcomp = calc_lowcomp(lowcomp, bndpsd[bin], next(bin), bin);
            }
            fastleak = bndpsd[bin] - fgain;
            slowleak = bndpsd[bin] - sgain;
            excite[bin] = fastleak - lowcomp;
            if !lfe_last(bin) && bndpsd[bin] <= next(bin) {
                begin = bin + 1;
                break;
            }
        }
        for bin in begin..bndend.min(22) {
            if !lfe_last(bin) {
                lowcomp = calc_lowcomp(lowcomp, bndpsd[bin], next(bin), bin);
            }
            fastleak -= fdecay;
            fastleak = fastleak.max(bndpsd[bin] - fgain);
            slowleak -= sdecay;
            slowleak = slowleak.max(bndpsd[bin] - sgain);
            excite[bin] = (fastleak - lowcomp).max(slowleak);
        }
        22
    } else {
        // The coupling channel: the leaks start from cplfleak and cplsleak (§7.2.2.1, p.65).
        let (f, s) = ch.leak.unwrap_or((0, 0));
        fastleak = (i32::from(f) << 8) + 768;
        slowleak = (i32::from(s) << 8) + 768;
        bndstrt
    };
    for bin in begin..bndend {
        fastleak -= fdecay;
        fastleak = fastleak.max(bndpsd[bin] - fgain);
        slowleak -= sdecay;
        slowleak = slowleak.max(bndpsd[bin] - sgain);
        excite[bin] = fastleak.max(slowleak);
    }

    // 7.2.2.5 Compute masking curve (p.68).
    let mut mask = [0i32; N_BANDS];
    for bin in bndstrt..bndend {
        if bndpsd[bin] < dbknee {
            excite[bin] += (dbknee - bndpsd[bin]) >> 2;
        }
        mask[bin] = excite[bin].max(hth[bin]);
    }

    // 7.2.2.6 Apply delta bit allocation (p.68–69).
    if ch.delta.active {
        let mut band = 0usize;
        for seg in 0..ch.delta.nseg.min(8) {
            band += usize::from(ch.delta.offst[seg]);
            let ba = i32::from(ch.delta.ba[seg]);
            let delta = if ba >= 4 {
                (ba - 3) << 7
            } else {
                (ba - 4) << 7
            };
            for _ in 0..ch.delta.len[seg] {
                let m = mask
                    .get_mut(band)
                    .ok_or(FrameError::Invalid("delta bit allocation past band 49"))?;
                *m += delta;
                band += 1;
            }
        }
    }

    // 7.2.2.7 Compute bit allocation (p.69–70); the printed `psd[i]` is `psd[k]`.
    let mut i = start;
    let mut j = usize::from(MASK_TAB[start]);
    loop {
        let lastbin = (usize::from(BAND_START[j]) + usize::from(BAND_SIZE[j])).min(end);
        let mut m = mask[j] - ch.snroffset - floor;
        if m < 0 {
            m = 0;
        }
        m &= 0x1fe0;
        m += floor;
        for k in i..lastbin {
            let address = ((psd[k] - m) >> 5).clamp(0, 63) as usize;
            bap[k] = BAP_TAB[address];
        }
        i = lastbin;
        j += 1;
        if end <= lastbin {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitalloc::{self as enc, FastGainCode, Params, SnrOffset};

    /// On what both carry (48 kHz, start 0, no delta), this module and the encoder's give the
    /// same bap for random exponent sets and every parameter code.
    #[test]
    fn agrees_with_the_encoders_allocation() {
        let mut s = 0x2545_f491u32;
        let mut next = |m: u32| {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            s % m
        };
        for trial in 0..2000 {
            let end = if trial % 7 == 0 {
                7
            } else {
                37 + 3 * next(61) as usize
            };
            let mut exps = [0u8; N_COEFS];
            let mut e = next(16) as i32;
            for x in exps.iter_mut().take(end) {
                e = (e + next(5) as i32 - 2).clamp(0, 24);
                *x = e as u8;
            }
            let codes = Codes {
                sdcycod: next(4) as u8,
                fdcycod: next(4) as u8,
                sgaincod: next(4) as u8,
                dbpbcod: next(4) as u8,
                floorcod: next(8) as u8,
            };
            let fg = next(8) as u8;
            let snr = SnrOffset {
                coarse: next(64) as u8,
                fine: next(16) as u8,
            };
            let mut ours = [0u8; N_COEFS];
            let delta = Delta::default();
            allocate(
                &Channel {
                    exps: &exps,
                    start: 0,
                    end,
                    fgaincod: fg,
                    snroffset: snr.value(),
                    leak: None,
                    delta: &delta,
                },
                &codes,
                0,
                &mut ours,
            )
            .unwrap_or_else(|e| panic!("{e}"));
            let p = Params {
                sdcycod: crate::bitalloc::SlowDecayCode::new(codes.sdcycod)
                    .unwrap_or_else(|| panic!()),
                fdcycod: crate::bitalloc::FastDecayCode::new(codes.fdcycod)
                    .unwrap_or_else(|| panic!()),
                sgaincod: crate::bitalloc::SlowGainCode::new(codes.sgaincod)
                    .unwrap_or_else(|| panic!()),
                dbpbcod: crate::bitalloc::DbPerBitCode::new(codes.dbpbcod)
                    .unwrap_or_else(|| panic!()),
                floorcod: crate::bitalloc::FloorCode::new(codes.floorcod)
                    .unwrap_or_else(|| panic!()),
            };
            let mut theirs = [0u8; N_COEFS];
            let fgc = FastGainCode::new(fg).unwrap_or_else(|| panic!());
            enc::decoder_bap(&exps, end, &p, fgc, snr, false, &mut theirs);
            assert_eq!(ours[..end], theirs[..end], "trial {trial}");
        }
    }

    /// A delta segment of ba 7 (+4·6 dB of mask, A/52 §7.2.2.6) lowers the bap of its bands and
    /// leaves the others; ba 0 (−4·6 dB) raises them.
    #[test]
    fn delta_moves_only_its_bands() {
        let exps = [6u8; N_COEFS];
        let run = |delta: &Delta| {
            let mut bap = [0u8; N_COEFS];
            allocate(
                &Channel {
                    exps: &exps,
                    start: 0,
                    end: 253,
                    fgaincod: 4,
                    snroffset: SnrOffset {
                        coarse: 15,
                        fine: 0,
                    }
                    .value(),
                    leak: None,
                    delta,
                },
                &Codes::EAC3_DEFAULT,
                0,
                &mut bap,
            )
            .unwrap_or_else(|e| panic!("{e}"));
            bap
        };
        let base = run(&Delta::default());
        let mut d = Delta {
            active: true,
            nseg: 1,
            ..Delta::default()
        };
        d.offst[0] = 30;
        d.len[0] = 2;
        d.ba[0] = 7;
        let down = run(&d);
        d.ba[0] = 0;
        let up = run(&d);
        for bin in 0..253 {
            let band = usize::from(MASK_TAB[bin]);
            if band == 30 || band == 31 {
                assert!(down[bin] < base[bin] && up[bin] > base[bin], "bin {bin}");
            } else {
                assert_eq!((down[bin], up[bin]), (base[bin], base[bin]), "bin {bin}");
            }
        }
        // A segment past band 49 is refused, not a panic.
        d.offst[0] = 49;
        d.len[0] = 2;
        let mut bap = [0u8; N_COEFS];
        let r = allocate(
            &Channel {
                exps: &exps,
                start: 0,
                end: 253,
                fgaincod: 4,
                snroffset: 0,
                leak: None,
                delta: &d,
            },
            &Codes::EAC3_DEFAULT,
            0,
            &mut bap,
        );
        assert!(r.is_err());
    }
}
