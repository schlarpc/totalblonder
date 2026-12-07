//! Scenarist SCC (`.scc`): CEA-608 byte pairs of field 1 with their time codes.
//!
//! The format (Scenarist's "SCC Format" description, as the broadcast tools that write it
//! use it): the first line `Scenarist_SCC V1.0`; then, separated by blank lines, lines of a
//! time code, a tab (or spaces) and hex words of four digits separated by spaces, each word
//! the two bytes of one pair as sent, parity bits included (`9420` is RCL on CC1, CTA-608-E
//! Table 52). The pairs of a line go one per frame from the frame of its time code, so a line
//! of 20 words takes 20 frames; the time code is that of the first word. SCC's frames are
//! 29.97 Hz ([`super::TimecodeRate::Ntsc`]); a drop-frame code (`;`) reads as the clock.
//!
//! Reported per line and skipped, never a panic: a line whose time code cannot be read, a
//! word that is not four hex digits, a pair with a byte of even parity (CTA-608-E §4.4.1: a
//! receiver ignores it; it is not sent).

use super::{Item, LineError, Parsed, Timecode, TimecodeRate};
use crate::cea608::Pair;

/// Parses an SCC file with time codes at `rate` (29.97 Hz is the format's; see the module
/// documentation).
pub fn parse(text: &str, rate: TimecodeRate) -> Parsed {
    let mut out = Parsed::default();
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut signed = false;
    for (i, raw) in text.lines().enumerate() {
        let l = raw.trim();
        let line = i + 1;
        if l.is_empty() {
            continue;
        }
        if !signed {
            signed = true;
            if l.starts_with("Scenarist_SCC") {
                continue;
            }
            out.errors.push(LineError {
                line,
                what: "no Scenarist_SCC header".into(),
            });
        }
        let mut parts = l.split_whitespace();
        let Some(tc) = parts.next() else { continue };
        let Some(at) = Timecode::parse(tc).and_then(|t| t.millis(rate)) else {
            out.errors.push(LineError {
                line,
                what: format!("cannot read the time code {tc:?}"),
            });
            continue;
        };
        let mut pairs = Vec::new();
        for w in parts {
            let v = (w.len() == 4)
                .then(|| u16::from_str_radix(w, 16).ok())
                .flatten();
            let Some(v) = v else {
                out.errors.push(LineError {
                    line,
                    what: format!("{w:?} is not a byte pair of four hex digits"),
                });
                continue;
            };
            match Pair::check(v.to_be_bytes()) {
                Ok(p) => pairs.push(p),
                Err(_) => out.errors.push(LineError {
                    line,
                    what: format!("{w} has a byte of even parity: not sent"),
                }),
            }
        }
        if !pairs.is_empty() {
            out.has_608[0] = true;
            out.items.push((at, Item::Pairs { field: 0, pairs }));
        }
    }
    if !signed {
        out.errors.push(LineError {
            line: 1,
            what: "no Scenarist_SCC header".into(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tb_subtitles::Millis;

    #[test]
    fn lines_words_and_errors() {
        let f = "Scenarist_SCC V1.0\n\n\
                 00:00:01:00\t9420 9420 94ae 94ae 9452 9452 c845 4c4c 4f80 942f 942f\n\n\
                 00:00:03;00\t942c 942c\n\n\
                 00:00:0x:00\t9420\n\
                 00:00:04:00\t9420 12345 9421 zz80\n";
        let p = parse(f, TimecodeRate::Ntsc);
        assert_eq!(p.items.len(), 3);
        assert_eq!(p.items[0].0, Millis(1001));
        let Item::Pairs { field, pairs } = &p.items[0].1 else {
            panic!()
        };
        assert_eq!((*field, pairs.len()), (0, 11));
        assert_eq!(pairs[0].values(), [0x14, 0x20]);
        assert_eq!(pairs[6].values(), [0x48, 0x45]); // "HE"
        // drop-frame 00:00:03;00 is frame 90
        assert_eq!(p.items[1].0, Millis(3003));
        // 9421: 0x21 has even parity; 12345 and zz80 are not words; the bad time code
        let lines: Vec<usize> = p.errors.iter().map(|e| e.line).collect();
        assert_eq!(lines, vec![7, 8, 8, 8], "{:?}", p.errors);
        assert!(p.has_608[0] && !p.has_dtvcc);
        // a file without the header is read and reported
        let p = parse("00:00:01:00 9420\n", TimecodeRate::Integer30);
        assert_eq!(p.items[0].0, Millis(1000));
        assert_eq!(p.errors[0].line, 1);
    }

    #[test]
    fn never_panics() {
        let mut x = 0x1357_9BDFu32;
        let base = "Scenarist_SCC V1.0\n\n00:00:01;00\t9420 9420 94ae c845 942f\n".as_bytes();
        for _ in 0..3000 {
            let mut b = base.to_vec();
            for _ in 0..4 {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                let k = (x as usize) % b.len();
                b[k] = b"0123456789abcdef:;. \t\nZ"[(x >> 8) as usize % 23];
            }
            let _ = parse(&String::from_utf8_lossy(&b), TimecodeRate::Ntsc);
        }
    }
}
