//! A light check of an access unit's NAL structure, so that the server muxes only what is
//! shaped like an access unit of this stream: the order of SCTE 128-2 §6.4.1 (access unit
//! delimiter, then SPS and PPS at an IDR picture, then SEI, then slices) and nothing else.
//! It reads NAL unit headers only, not their contents.

/// The NAL unit types an access unit of ours may hold (H.264 Table 7-1): 1 (non-IDR slice), 5
/// (IDR slice), 6 (SEI), 7 (SPS), 8 (PPS), 9 (access unit delimiter). No filler (12): the
/// stream runs without it (`nal-hrd` VBR, SPEC §8.2).
pub const ALLOWED: [u8; 6] = [1, 5, 6, 7, 8, 9];

/// The NAL units of an Annex B byte stream: (type, `nal_ref_idc`, offset of the header).
pub fn nal_units(b: &[u8]) -> Vec<(u8, u8, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 3 <= b.len() {
        if b[i] == 0 && b[i + 1] == 0 && b[i + 2] == 1 {
            let h = i + 3;
            if let Some(&byte) = b.get(h) {
                out.push((byte & 0x1f, (byte >> 5) & 3, h));
            }
            i = h;
        } else {
            i += 1;
        }
    }
    out
}

/// Checks an access unit: an IDR one when `idr`. Returns what is wrong.
pub fn check(b: &[u8], idr: bool) -> Result<(), &'static str> {
    if !(b.starts_with(&[0, 0, 0, 1]) || b.starts_with(&[0, 0, 1])) {
        return Err("does not start with a start code");
    }
    let nals = nal_units(b);
    let mut it = nals.iter();
    match it.next() {
        Some((9, _, _)) => {}
        _ => return Err("the first NAL unit is not an access unit delimiter"),
    }
    let (mut sps, mut pps, mut vcl) = (false, false, false);
    for &(t, ref_idc, at) in it {
        if b.get(at).is_some_and(|h| h & 0x80 != 0) {
            return Err("forbidden_zero_bit set");
        }
        if !ALLOWED.contains(&t) {
            return Err("a NAL unit type outside the stream's");
        }
        match t {
            9 => return Err("a second access unit delimiter"),
            7 | 8 => {
                if !idr {
                    return Err("parameter sets outside an IDR access unit");
                }
                if vcl || (t == 7 && (sps || pps)) || (t == 8 && (!sps || pps)) {
                    return Err("parameter sets out of order");
                }
                if t == 7 {
                    sps = true;
                } else {
                    pps = true;
                }
            }
            6 => {
                if vcl {
                    return Err("SEI after a slice");
                }
                if idr && !pps {
                    return Err("SEI before the parameter sets");
                }
            }
            5 => {
                if !idr || ref_idc == 0 {
                    return Err("an IDR slice where none belongs");
                }
                vcl = true;
            }
            _ => {
                // 1
                if idr {
                    return Err("a non-IDR slice in an IDR access unit");
                }
                vcl = true;
            }
        }
    }
    if !vcl {
        return Err("no slice");
    }
    if idr && !(sps && pps) {
        return Err("an IDR access unit without SPS and PPS");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nal(t: u8, ref_idc: u8) -> Vec<u8> {
        vec![0, 0, 0, 1, (ref_idc << 5) | t, 0xaa, 0xbb]
    }

    fn au(parts: &[(u8, u8)]) -> Vec<u8> {
        parts.iter().flat_map(|&(t, r)| nal(t, r)).collect()
    }

    #[test]
    fn well_formed_access_units_pass() {
        check(
            &au(&[(9, 0), (7, 3), (8, 3), (6, 0), (6, 0), (5, 3), (5, 3)]),
            true,
        )
        .unwrap();
        check(&au(&[(9, 0), (6, 0), (1, 2)]), false).unwrap();
        check(&au(&[(9, 0), (1, 0)]), false).unwrap();
    }

    #[test]
    fn malformed_access_units_are_refused() {
        for (parts, idr) in [
            (&[(7, 3), (8, 3), (5, 3)][..], true),         // no delimiter
            (&[(9, 0), (8, 3), (7, 3), (5, 3)][..], true), // PPS before SPS
            (&[(9, 0), (6, 0), (7, 3), (8, 3), (5, 3)][..], true), // SEI first
            (&[(9, 0), (5, 3)][..], true),                 // no parameter sets
            (&[(9, 0), (7, 3), (8, 3), (1, 3)][..], true), // non-IDR slice
            (&[(9, 0), (5, 3)][..], false),                // IDR slice in a non-IDR AU
            (&[(9, 0), (7, 3), (8, 3), (1, 3)][..], false), // parameter sets in a non-IDR AU
            (&[(9, 0), (1, 2), (6, 0)][..], false),        // SEI after a slice
            (&[(9, 0), (1, 2), (12, 0)][..], false),       // filler
            (&[(9, 0), (9, 0), (1, 2)][..], false),        // two delimiters
            (&[(9, 0), (6, 0)][..], false),                // no slice
            (&[(9, 0), (7, 3), (8, 3), (5, 0)][..], true), // IDR with nal_ref_idc 0
        ] {
            assert!(check(&au(parts), idr).is_err(), "{parts:?}");
        }
        assert!(check(&[], false).is_err());
        assert!(check(&[1, 2, 3, 4], false).is_err());
        let mut f = au(&[(9, 0), (1, 2)]);
        f[11] |= 0x80;
        assert!(check(&f, false).is_err());
    }
}
