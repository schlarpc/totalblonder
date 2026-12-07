//! MacCaption MCC (`.mcc`): caption distribution packets with their time codes.
//!
//! The format (Telestream's "MacCaption MCC file format", V1.0 and V2.0, as `ffmpeg`'s and
//! `libcaption`'s readers implement it): the line `File Format=MacCaption_MCC V1.0` (or
//! `V2.0`), comment lines (`//`), header lines (`UUID=`, `Creation Program=`, `Time Code
//! Rate=` of `24`, `25`, `30`, `30DF`, `50`, `60`, `60DF`), then one line per frame: a time
//! code, a tab, and the frame's SMPTE 291M ancillary data packet in hex: DID `61`, SDID `01`
//! (CEA-708 caption distribution packet, SMPTE 334-1 Table 1), the data count, the packet, a
//! checksum. Runs of common bytes are written as letters:
//!
//! | letter | bytes |
//! |---|---|
//! | `G` to `O` | `FA 00 00` repeated 1 to 9 times (padding constructs) |
//! | `P`, `Q`, `R` | `FB 80 80`, `FC 80 80`, `FD 80 80` |
//! | `S` | `96 69` (`cdp_identifier`) |
//! | `T` | `61 01` (DID, SDID) |
//! | `U` | `E1 00 00 00` |
//! | `Z` | `00` |
//!
//! The caption distribution packet (SMPTE 334-2 §5, CTA-708-E §11): `cdp_identifier`
//! `0x9669`, `cdp_length`, the frame rate, the flags, the sequence counter, then sections by
//! their ids: `0x71` time code (4 bytes), `0x72` `cc_data` (marker bits and `cc_count`, then
//! `cc_count` constructs of three bytes as in `cc_data()`, CTA-708-E §4.4), `0x73` service
//! information (its count of 7-byte entries), `0x75` to `0xEF` future sections (an id and a
//! length), `0x74` the footer. Of the constructs: valid `cc_type` 0 and 1 are CEA-608 pairs
//! of field 1 and 2 (null pairs are padding), valid `cc_type` 3 and 2 start and continue a
//! DTVCC caption channel packet (CTA-708-E §5), which are joined and placed at the frame
//! where they begin.
//!
//! Reported per line and skipped, never a panic: an unreadable time code, a letter or digit
//! that is not of the format, a packet that is not DID 0x61 / SDID 0x01 or whose counts run
//! past its end, a CDP without its identifier, a CEA-608 pair of bad parity.

use std::collections::HashMap;

use super::{Item, LineError, Parsed, Timecode, TimecodeRate};
use crate::cea608::Pair;
use crate::cea708::packet::{Packet, Reassembler};

/// The bytes of a line's hex with the compression letters expanded; `Err` names the first
/// character that is neither.
pub fn expand(hex: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(hex.len());
    let mut nib: Option<u8> = None;
    for c in hex.chars() {
        if let Some(d) = c.to_digit(16) {
            let d = d as u8;
            match nib.take() {
                Some(h) => out.push((h << 4) | d),
                None => nib = Some(d),
            }
            continue;
        }
        if nib.is_some() {
            return Err(format!("{c:?} inside a byte"));
        }
        match c.to_ascii_uppercase() {
            k @ 'G'..='O' => {
                for _ in 0..(k as u8 - b'F') {
                    out.extend_from_slice(&[0xFA, 0, 0]);
                }
            }
            'P' => out.extend_from_slice(&[0xFB, 0x80, 0x80]),
            'Q' => out.extend_from_slice(&[0xFC, 0x80, 0x80]),
            'R' => out.extend_from_slice(&[0xFD, 0x80, 0x80]),
            'S' => out.extend_from_slice(&[0x96, 0x69]),
            'T' => out.extend_from_slice(&[0x61, 0x01]),
            'U' => out.extend_from_slice(&[0xE1, 0, 0, 0]),
            'Z' => out.push(0),
            _ => return Err(format!("{c:?} is no hex digit or MCC letter")),
        }
    }
    if nib.is_some() {
        return Err("an odd number of hex digits".into());
    }
    Ok(out)
}

/// The `cc_data` constructs of one ancillary packet (DID, SDID, DC, CDP, checksum).
pub fn constructs(anc: &[u8]) -> Result<Vec<[u8; 3]>, String> {
    let [0x61, 0x01, dc, rest @ ..] = anc else {
        return Err("not a CEA-708 ancillary packet (DID 61, SDID 01)".into());
    };
    let cdp = rest
        .get(..usize::from(*dc))
        .ok_or_else(|| format!("a data count of {dc} past the line's end"))?;
    let [0x96, 0x69, len, _rate, _flags, _s0, _s1, after_header @ ..] = cdp else {
        return Err("no cdp_identifier 0x9669".into());
    };
    let mut sections: &[u8] = after_header;
    if usize::from(*len) > cdp.len() {
        return Err(format!("a cdp_length of {len} past the packet's end"));
    }
    let mut out = Vec::new();
    while let Some((&id, rest)) = sections.split_first() {
        match id {
            0x71 => sections = rest.get(4..).ok_or("a time code section cut short")?,
            0x72 => {
                let n = usize::from(*rest.first().ok_or("a cc_data section cut short")? & 0x1F);
                let body = rest
                    .get(1..1 + 3 * n)
                    .ok_or_else(|| format!("{n} constructs past the packet's end"))?;
                for c in body.as_chunks::<3>().0 {
                    out.push(*c);
                }
                sections = &rest[1 + 3 * n..];
            }
            0x73 => {
                let n = usize::from(*rest.first().ok_or("a service section cut short")? & 0x0F);
                sections = rest
                    .get(1 + 7 * n..)
                    .ok_or("a service section past the packet's end")?;
            }
            0x74 => break,
            0x75..=0xEF => {
                let n = usize::from(*rest.first().ok_or("a section cut short")?);
                sections = rest.get(1 + n..).ok_or("a section past the packet's end")?;
            }
            other => return Err(format!("a CDP section id 0x{other:02X}")),
        }
    }
    Ok(out)
}

/// Parses an MCC file (see the module documentation).
pub fn parse(text: &str) -> Parsed {
    let mut out = Parsed::default();
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut rate: Option<TimecodeRate> = None;
    let mut asm = Reassembler::new();
    // the frame time each DTVCC packet began at
    let mut began: Option<tb_subtitles::Millis> = None;
    let mut signed = false;
    let rates: HashMap<&str, TimecodeRate> = [
        ("24", TimecodeRate::Integer24),
        ("23.98", TimecodeRate::Film),
        ("25", TimecodeRate::Integer25),
        ("30", TimecodeRate::Integer30),
        ("30DF", TimecodeRate::Ntsc),
        ("29.97", TimecodeRate::Ntsc),
        ("60", TimecodeRate::Integer60),
        ("60DF", TimecodeRate::Ntsc60),
        ("59.94", TimecodeRate::Ntsc60),
    ]
    .into_iter()
    .collect();
    for (i, raw) in text.lines().enumerate() {
        let line = i + 1;
        let l = raw.trim();
        if l.is_empty() || l.starts_with("//") {
            continue;
        }
        if !signed {
            signed = true;
            if l.starts_with("File Format=MacCaption_MCC") {
                continue;
            }
            out.errors.push(LineError {
                line,
                what: "no File Format=MacCaption_MCC header".into(),
            });
        }
        if let Some((k, v)) = l.split_once('=') {
            if k.trim() == "Time Code Rate" {
                match rates.get(v.trim()) {
                    Some(r) => rate = Some(*r),
                    None => out.errors.push(LineError {
                        line,
                        what: format!("a Time Code Rate of {v:?} is not read"),
                    }),
                }
            }
            continue;
        }
        let mut parts = l.split_whitespace();
        let (Some(tc), Some(hex)) = (parts.next(), parts.next()) else {
            out.errors.push(LineError {
                line,
                what: "not a time code and a packet".into(),
            });
            continue;
        };
        // (MCC 2.0's field mark after the frames)
        let tc_main = tc.get(..11).unwrap_or(tc);
        let r = rate.unwrap_or(TimecodeRate::Ntsc);
        let Some(at) = Timecode::parse(tc_main).and_then(|t| t.millis(r)) else {
            out.errors.push(LineError {
                line,
                what: format!("cannot read the time code {tc:?}"),
            });
            continue;
        };
        let cons = match expand(hex).and_then(|b| constructs(&b)) {
            Ok(c) => c,
            Err(what) => {
                out.errors.push(LineError { line, what });
                continue;
            }
        };
        let mut pairs: [Vec<Pair>; 2] = [Vec::new(), Vec::new()];
        for c in cons {
            let valid = c[0] & 0x04 != 0;
            let ty = c[0] & 0x03;
            let data = [c[1], c[2]];
            match ty {
                0 | 1 if valid => match Pair::check(data) {
                    Ok(p) if !p.is_null() => pairs[usize::from(ty)].push(p),
                    Ok(_) => {}
                    Err(_) => out.errors.push(LineError {
                        line,
                        what: format!("a CEA-608 pair {:02x}{:02x} of bad parity", c[1], c[2]),
                    }),
                },
                2 | 3 => {
                    if valid && ty == 3 {
                        began = Some(at);
                    }
                    let mut done = Vec::new();
                    asm.feed(valid, ty, data, &mut done);
                    for mut pk in done {
                        if let Some(h) = pk.first_mut() {
                            *h &= 0x3F;
                        }
                        match Packet::from_bytes(pk) {
                            Some(p) => {
                                out.has_dtvcc = true;
                                out.items.push((began.unwrap_or(at), Item::Dtvcc(p)));
                            }
                            None => out.errors.push(LineError {
                                line,
                                what: "a DTVCC packet whose size is not its header's".into(),
                            }),
                        }
                    }
                }
                _ => {}
            }
        }
        for (f, ps) in pairs.into_iter().enumerate() {
            // (one pair a field per frame: more in one line go to the frames after)
            if !ps.is_empty() {
                out.has_608[f] = true;
                out.items.push((
                    at,
                    Item::Pairs {
                        field: f as u8,
                        pairs: ps,
                    },
                ));
            }
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tb_subtitles::Millis;

    /// An MCC line's packet: DID, SDID, DC, a CDP with `cc` (cc_count 20 at 29.97 Hz), a
    /// footer, and a checksum (not checked).
    pub(crate) fn anc(cc: &[[u8; 3]]) -> Vec<u8> {
        let mut cdp = vec![
            0x96,
            0x69,
            0,
            0x4F,
            0x43,
            0x00,
            0x01,
            0x72,
            0xE0 | cc.len() as u8,
        ];
        for c in cc {
            cdp.extend_from_slice(c);
        }
        cdp.extend_from_slice(&[0x74, 0x00, 0x01, 0x00]);
        cdp[2] = cdp.len() as u8;
        let mut a = vec![0x61, 0x01, cdp.len() as u8];
        a.extend_from_slice(&cdp);
        a.push(0);
        a
    }

    #[test]
    fn letters() {
        assert_eq!(
            expand("T52S524F67ZZ72F4").unwrap(),
            vec![
                0x61, 0x01, 0x52, 0x96, 0x69, 0x52, 0x4F, 0x67, 0, 0, 0x72, 0xF4
            ]
        );
        assert_eq!(expand("H").unwrap(), vec![0xFA, 0, 0, 0xFA, 0, 0]);
        assert_eq!(expand("O").unwrap().len(), 27);
        assert_eq!(expand("PQRU").unwrap().len(), 13);
        assert!(expand("F").is_err());
        assert!(expand("FV").is_err());
        assert!(expand("F0Z").is_ok());
        assert!(expand("FZ0").is_err());
    }

    /// A line in the format's form, as MacCaption writes a 29.97 Hz frame: DID/SDID, DC 0x49,
    /// cdp_identifier, cdp_length 0x49, frame rate 4 (29.97) with its reserved bits, flags
    /// 0x67, sequence 0, cc_data with cc_count 20, the footer, the checksums.
    #[test]
    fn a_line_of_the_format() {
        // FC 94 20: field 1, RCL; R = FD 80 80: field 2 null; FF 01 21: a DTVCC packet of one
        // pair (size code 1); O and N: 17 padding constructs (FA 00 00, not valid)
        let line = "00:00:00;02\tT49S494F67ZZ72F4FC9420RFF0121ON740000FFBB";
        let f = format!("File Format=MacCaption_MCC V1.0\n\nTime Code Rate=30DF\n\n{line}\n");
        let p = parse(&f);
        assert_eq!(p.errors, vec![]);
        assert!(p.has_dtvcc && p.has_608[0] && !p.has_608[1]);
        assert_eq!(p.items.len(), 2, "{:?}", p.items);
        assert!(matches!(&p.items[0].1, Item::Dtvcc(k) if k.bytes() == [0x01, 0x21]));
        assert!(
            matches!(&p.items[1].1, Item::Pairs { field: 0, pairs } if pairs[0].values() == [0x14, 0x20])
        );
        assert_eq!(p.items[1].0, Millis(67));
    }

    #[test]
    fn errors_by_line_and_no_panic() {
        let good = anc(&[[0xFC, 0x94, 0x20]]);
        let hex: String = good.iter().map(|b| format!("{b:02X}")).collect();
        let f = format!(
            "File Format=MacCaption_MCC V2.0\nTime Code Rate=50\n\
             00:00:01:00\t{hex}\n\
             00:00:01:xx\t{hex}\n\
             00:00:02:00\t6201{}\n\
             00:00:03:00\tT02S9\n\
             00:00:04:00\tV\n\
             00:00:05:00\n",
            &hex[4..]
        );
        let p = parse(&f);
        let lines: Vec<usize> = p.errors.iter().map(|e| e.line).collect();
        assert_eq!(lines, vec![2, 4, 5, 6, 7, 8], "{:?}", p.errors);
        assert_eq!(p.items.len(), 1);
        let mut x = 0x0BAD_F00Du32;
        for _ in 0..3000 {
            let mut b = f.as_bytes().to_vec();
            for _ in 0..4 {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                let k = (x as usize) % b.len();
                b[k] = b"0123456789ABCDEFGHOPQRSTUZ:;\t\n"[(x >> 8) as usize % 30];
            }
            let _ = parse(&String::from_utf8_lossy(&b));
        }
    }
}
