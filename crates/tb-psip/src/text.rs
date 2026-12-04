//! Text types: ISO 639 language codes, channel short names, and the A/65
//! `multiple_string_structure` (A/65 §6.10 Table 6.39, p.79–82; `docs/notes/standards-digest.md`
//! §3.8).

use crate::Error;

/// An ISO 639-2/B language code: three lower-case ASCII letters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Lang([u8; 3]);

impl Lang {
    /// English.
    pub const ENG: Lang = Lang(*b"eng");
    /// Spanish.
    pub const SPA: Lang = Lang(*b"spa");

    /// `code` if it is three ASCII letters (lower-cased).
    pub fn new(code: &str) -> Result<Lang, Error> {
        let b = code.as_bytes();
        if b.len() != 3 || !b.iter().all(u8::is_ascii_alphabetic) {
            return Err(Error::Lang(code.to_owned()));
        }
        Ok(Lang([
            b[0].to_ascii_lowercase(),
            b[1].to_ascii_lowercase(),
            b[2].to_ascii_lowercase(),
        ]))
    }

    /// The three bytes.
    pub const fn bytes(self) -> [u8; 3] {
        self.0
    }
}

/// A virtual channel's `short_name`: one to seven UTF-16 code units (A/65 §6.3.1, p.31–32).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ShortName(Vec<u16>);

impl ShortName {
    /// `s` if it is 1–7 UTF-16 code units and contains no NUL.
    pub fn new(s: &str) -> Result<ShortName, Error> {
        let u: Vec<u16> = s.encode_utf16().collect();
        if u.is_empty() || u.len() > 7 || u.contains(&0) {
            return Err(Error::ShortName(s.to_owned()));
        }
        Ok(ShortName(u))
    }

    /// The text.
    pub fn text(&self) -> String {
        String::from_utf16_lossy(&self.0)
    }

    /// The 14 bytes of the field: big-endian code units, padded with 0x0000.
    pub fn field(&self) -> [u8; 14] {
        let mut b = [0u8; 14];
        for (i, u) in self.0.iter().enumerate() {
            b[2 * i..2 * i + 2].copy_from_slice(&u.to_be_bytes());
        }
        b
    }
}

/// One string of a multiple-string structure: a language and its text.
///
/// Encoding (our choice, the digest's recommendation): one segment per at most 255 bytes,
/// `compression_type` 0x00; `mode` 0x00 (Latin-1, U+0000–U+00FF) when every character fits,
/// otherwise `mode` 0x3F (UTF-16, most significant byte first; A/65 Table 6.41, p.82). No
/// Huffman compression.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LangString {
    /// The language.
    pub lang: Lang,
    /// The text.
    pub text: String,
}

/// A `multiple_string_structure` value. The empty structure (`number_strings` 0) is the
/// recommended form of a null string (A/65 §6.10, p.80).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct Mss(pub Vec<LangString>);

impl Mss {
    /// One English string.
    pub fn eng(text: &str) -> Mss {
        Mss(vec![LangString {
            lang: Lang::ENG,
            text: text.to_owned(),
        }])
    }

    /// Appends the encoding to `out`.
    pub fn write(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        let n = u8::try_from(self.0.len()).map_err(|_| Error::TooLong("number_strings"))?;
        out.push(n);
        for s in &self.0 {
            out.extend_from_slice(&s.lang.bytes());
            let (mode, bytes, seg) = encode(&s.text);
            let ns = u8::try_from(bytes.len().div_ceil(seg))
                .map_err(|_| Error::TooLong("number_segments"))?;
            write_segments(mode, &bytes, seg, ns, out);
        }
        Ok(())
    }

    /// The encoding as bytes.
    pub fn to_bytes(&self) -> Result<Vec<u8>, Error> {
        let mut v = Vec::new();
        self.write(&mut v)?;
        Ok(v)
    }
}

/// The mode, the bytes and the segment size of `text`: `mode` 0x00 with one byte per character
/// when every character is in U+0000–U+00FF, otherwise `mode` 0x3F with UTF-16 code units.
fn encode(text: &str) -> (u8, Vec<u8>, usize) {
    if text.chars().all(|c| u32::from(c) <= 0xFF) {
        let b = text.chars().map(|c| u32::from(c) as u8).collect();
        (0x00, b, SEGMENT_LATIN1)
    } else {
        let b = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
        (0x3F, b, SEGMENT_UTF16)
    }
}

/// Bytes in a Latin-1 segment: `number_bytes` is 8 bits (A/65 Table 6.39).
const SEGMENT_LATIN1: usize = 255;
/// Bytes in a UTF-16 segment: even, so a segment never splits a code unit.
const SEGMENT_UTF16: usize = 254;
/// Bytes around the text of a one-string structure: `number_strings`, the language and
/// `number_segments`.
const STRING_OVERHEAD: usize = 1 + 3 + 1;
/// Bytes before the text of each segment: `compression_type`, `mode`, `number_bytes`.
const SEGMENT_OVERHEAD: usize = 3;

/// `number_segments` (the caller's `ns`, the count of `seg`-byte chunks of `bytes`) and the
/// segments, uncompressed.
fn write_segments(mode: u8, bytes: &[u8], seg: usize, ns: u8, out: &mut Vec<u8>) {
    out.push(ns);
    for c in bytes.chunks(seg) {
        out.push(0x00); // compression_type: none
        out.push(mode);
        out.push(c.len() as u8);
        out.extend_from_slice(c);
    }
}

/// The most bytes a one-string structure of `units` UTF-16 code units can take: every unit two
/// bytes, in segments of [`SEGMENT_UTF16`].
const fn worst_bytes(units: usize) -> usize {
    let text = 2 * units;
    STRING_OVERHEAD + text.div_ceil(SEGMENT_UTF16) * SEGMENT_OVERHEAD + text
}

/// The longest event title, in UTF-16 code units (one per Latin-1 character). The field limit
/// is `title_length`, 8 bits (A/65 §6.5 Table 6.11), which a title of this length cannot reach
/// in either encoding; the figure itself is what a guide shows: a series name with an episode
/// name runs to some 90 characters.
pub const TITLE_UNITS: usize = 96;

/// The longest event description, in UTF-16 code units. The field limit is the one ETT section
/// an ETM has (4,096 bytes, A/65 §6.6 Table 6.13), which a description of this length cannot
/// reach; the figure itself is the long synopsis of a listings service.
pub const DESCRIPTION_UNITS: usize = 1000;

// title_text fits title_length.
const _: () = assert!(worst_bytes(TITLE_UNITS) <= 255);
// An ETM fits its section: header 8, protocol_version 1, ETM_id 4, CRC 4.
const _: () = assert!(8 + 1 + 4 + worst_bytes(DESCRIPTION_UNITS) + 4 <= 4096);
// number_segments fits its 8 bits.
const _: () = assert!((2 * DESCRIPTION_UNITS).div_ceil(SEGMENT_UTF16) <= 255);

/// Whether `c` is not text for a receiver to draw: a C0 or C1 control character (U+0000–U+001F,
/// U+007F–U+009F), which A/65 Table 6.41 gives no meaning in mode 0x00 or 0x3F, or a Unicode
/// line or paragraph separator.
fn is_control(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')
}

/// `text` as one line of plain text, and of that the start that is at most `max` UTF-16 code
/// units, cut between characters. Each run of spaces and control characters ([`is_control`]:
/// line breaks, tabs, escapes) becomes one space, and none is kept at either end.
fn bounded(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut units = 0;
    let mut gap = false;
    for c in text.chars() {
        if c == ' ' || is_control(c) {
            gap = !out.is_empty();
            continue;
        }
        units += usize::from(gap) + c.len_utf16();
        if units > max {
            break;
        }
        if gap {
            out.push(' ');
            gap = false;
        }
        out.push(c);
    }
    out
}

/// English guide text of a bounded length, written as a one-string structure. Writing cannot
/// fail: the length checks are the constant assertions above.
fn write_bounded(text: &str, out: &mut Vec<u8>) {
    out.push(1); // number_strings
    out.extend_from_slice(&Lang::ENG.bytes());
    let (mode, bytes, seg) = encode(text);
    write_segments(mode, &bytes, seg, bytes.len().div_ceil(seg) as u8, out);
}

/// An event's title (`title_text`, A/65 §6.5): English text of at most [`TITLE_UNITS`] UTF-16
/// code units, with no control character. Every value fits the EIT's `title_length`, so writing one cannot fail.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct Title(String);

impl Title {
    /// `text` on one line without control characters (each run of them and of spaces is one
    /// space), and of that the start that fits, cut between characters.
    pub fn new(text: &str) -> Title {
        Title(bounded(text, TITLE_UNITS))
    }

    /// The text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The multiple-string structure, at most 255 bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut v = Vec::new();
        write_bounded(&self.0, &mut v);
        v
    }
}

/// An event's description (the `extended_text_message` of its ETM, A/65 §6.6): English text
/// of at most [`DESCRIPTION_UNITS`] UTF-16 code units, with no control character. Every value
/// fits one ETT section, so
/// writing one cannot fail.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct Description(String);

impl Description {
    /// `text` on one line without control characters (each run of them and of spaces is one
    /// space), and of that the start that fits, cut between characters.
    pub fn new(text: &str) -> Description {
        Description(bounded(text, DESCRIPTION_UNITS))
    }

    /// The text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Its length in UTF-16 code units.
    pub fn units(&self) -> usize {
        self.0.encode_utf16().count()
    }

    /// Appends the multiple-string structure to `out`.
    pub fn write(&self, out: &mut Vec<u8>) {
        write_bounded(&self.0, out);
    }
}

/// Decodes a multiple-string structure written with modes 0x00 or 0x3F and no compression
/// (what [`Mss::write`] produces); for tests and checkers. Returns the strings and the bytes
/// used.
pub fn parse_mss(b: &[u8]) -> Option<(Vec<(Lang, String)>, usize)> {
    let mut i = 0;
    let n = *b.first()?;
    i += 1;
    let mut out = Vec::new();
    for _ in 0..n {
        let l = b.get(i..i + 3)?;
        let lang = Lang([l[0], l[1], l[2]]);
        i += 3;
        let segs = *b.get(i)?;
        i += 1;
        let mut text = String::new();
        let mut utf16 = Vec::new();
        for _ in 0..segs {
            let comp = *b.get(i)?;
            let mode = *b.get(i + 1)?;
            let len = usize::from(*b.get(i + 2)?);
            let d = b.get(i + 3..i + 3 + len)?;
            i += 3 + len;
            if comp != 0 {
                return None;
            }
            match mode {
                0x00 => text.extend(d.iter().map(|&c| char::from(c))),
                0x3F => utf16.extend(
                    d.chunks(2)
                        .map(|p| u16::from_be_bytes([p[0], *p.get(1).unwrap_or(&0)])),
                ),
                _ => return None,
            }
        }
        if !utf16.is_empty() {
            text.push_str(&String::from_utf16(&utf16).ok()?);
        }
        out.push((lang, text));
    }
    Some((out, i))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lang() {
        assert_eq!(Lang::new("ENG").unwrap(), Lang::ENG);
        assert!(Lang::new("en").is_err());
        assert!(Lang::new("e1g").is_err());
    }

    #[test]
    fn short_name() {
        let n = ShortName::new("WALL").unwrap();
        assert_eq!(&n.field()[..8], &[0, b'W', 0, b'A', 0, b'L', 0, b'L']);
        assert!(n.field()[8..].iter().all(|&b| b == 0));
        assert!(ShortName::new("EIGHTCHR").is_err());
        assert!(ShortName::new("").is_err());
    }

    #[test]
    fn mss_latin1_and_utf16_round_trip() {
        for text in [
            "Live Wall",
            "Caf\u{e9} \u{bf}qu\u{e9}?",
            "\u{65e5}\u{672c}",
            &"x".repeat(600),
            "",
        ] {
            let m = Mss::eng(text);
            let b = m.to_bytes().unwrap();
            let (s, used) = parse_mss(&b).unwrap();
            assert_eq!(used, b.len());
            assert_eq!(s, vec![(Lang::ENG, text.to_owned())]);
        }
        assert_eq!(Mss::default().to_bytes().unwrap(), vec![0]);
    }
    /// Guide text from outside with C0 and C1 control characters, in Latin-1 and beside
    /// characters that need UTF-16: none reaches the bytes of the table. A run of them or of
    /// spaces is one space, so words on two lines stay two words.
    #[test]
    fn guide_text_has_no_control_characters() {
        let every: String = (0u32..=0x9F)
            .filter_map(char::from_u32)
            .filter(|c| c.is_control())
            .collect();
        assert_eq!(every.chars().count(), 65);
        for (text, want) in [
            ("Late\r\n\tshow", "Late show"),
            ("\u{1b}[2JLate\u{0}show\u{7f}", "[2JLate show"),
            ("\u{85}Caf\u{e9}\u{9b}31m \u{9f}", "Caf\u{e9} 31m"),
            ("\u{65e5}\u{2028}\u{672c}\u{2029}", "\u{65e5} \u{672c}"),
            ("  two   spaces  ", "two spaces"),
            (&format!("a{every}b"), "a b"),
            (&every, ""),
        ] {
            let t = Title::new(text);
            let d = Description::new(text);
            assert_eq!((t.as_str(), d.as_str()), (want, want));
            let mut b = t.to_bytes();
            d.write(&mut b);
            let (s, used) = parse_mss(&b).unwrap();
            assert_eq!(s[0].1, want);
            let (s, _) = parse_mss(&b[used..]).unwrap();
            assert_eq!(s[0].1, want);
            assert!(!s[0].1.chars().any(is_control));
        }
        // The space that stands for a run counts toward the limit, and none ends the text.
        let t = Title::new(&"ab\n".repeat(100));
        assert_eq!(t.as_str().len(), TITLE_UNITS - 1);
        assert!(t.as_str().ends_with("ab"));
    }

    /// The titles and descriptions of the audit: longer than their fields. Each is cut between
    /// characters to a length that its field carries in either encoding.
    #[test]
    fn guide_text_always_fits_its_field() {
        let astral = "\u{1F4FA}".repeat(5000);
        for text in [
            "x".repeat(248),
            "\u{65e5}".repeat(124),
            "\u{e9}".repeat(5000),
            "\u{65e5}".repeat(5000),
            astral.clone(),
            format!("x{astral}"),
            String::new(),
        ] {
            let t = Title::new(&text);
            assert!(text.starts_with(t.as_str()));
            assert!(!t.as_str().is_empty() || text.is_empty());
            assert!(t.as_str().encode_utf16().count() <= TITLE_UNITS);
            let b = t.to_bytes();
            assert!(b.len() <= 255, "{}", b.len());
            let (s, used) = parse_mss(&b).unwrap();
            assert_eq!((used, s[0].1.as_str()), (b.len(), t.as_str()));

            let d = Description::new(&text);
            assert!(text.starts_with(d.as_str()));
            assert!(d.units() <= DESCRIPTION_UNITS);
            let mut b = Vec::new();
            d.write(&mut b);
            assert!(8 + 1 + 4 + b.len() + 4 <= 4096);
            let (s, used) = parse_mss(&b).unwrap();
            assert_eq!((used, s[0].1.as_str()), (b.len(), d.as_str()));
        }
        // A short text is kept whole, and the bounded writer agrees with the general one.
        assert_eq!(Title::new("Late show").as_str(), "Late show");
        assert_eq!(
            Title::new("Late show").to_bytes(),
            Mss::eng("Late show").to_bytes().unwrap()
        );
        assert_eq!(Title::new("").to_bytes(), Mss::eng("").to_bytes().unwrap());
        // A cut never splits a surrogate pair: 96 units hold 48 astral characters.
        assert_eq!(Title::new(&astral).as_str().chars().count(), 48);
        assert_eq!(
            Title::new(&format!("x{astral}")).as_str().chars().count(),
            48
        );
    }
}
