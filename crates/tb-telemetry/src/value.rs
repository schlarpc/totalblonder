//! A field's value.

use std::borrow::Cow;
use std::fmt;

/// A field's value: what an OTLP attribute can hold, less arrays and maps.
#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    /// A flag.
    Bool(bool),
    /// A signed integer.
    I64(i64),
    /// An unsigned integer (exported as a signed one, saturating).
    U64(u64),
    /// A real number.
    F64(f64),
    /// Text.
    Str(Cow<'static, str>),
}

impl Val {
    /// A duration in milliseconds: name the field `…_ms`.
    pub fn ms(d: std::time::Duration) -> Val {
        Val::F64(d.as_secs_f64() * 1e3)
    }

    /// `self + other` when both are numbers, else `other`.
    pub(crate) fn plus(&self, other: Val) -> Val {
        match (self, other) {
            (Val::U64(a), Val::U64(b)) => Val::U64(a.saturating_add(b)),
            (Val::I64(a), Val::I64(b)) => Val::I64(a.saturating_add(b)),
            (Val::U64(a), Val::I64(b)) => Val::I64((*a as i64).saturating_add(b)),
            (Val::I64(a), Val::U64(b)) => Val::I64(a.saturating_add(b as i64)),
            (Val::F64(a), Val::F64(b)) => Val::F64(a + b),
            (Val::F64(a), Val::U64(b)) => Val::F64(a + b as f64),
            (Val::F64(a), Val::I64(b)) => Val::F64(a + b as f64),
            (Val::U64(a), Val::F64(b)) => Val::F64(*a as f64 + b),
            (Val::I64(a), Val::F64(b)) => Val::F64(*a as f64 + b),
            (_, b) => b,
        }
    }
}

/// Whether `c` may be printed as it is in a bare (unquoted) value: it does not end or split
/// the value (whitespace, `=`, `"`), and the quoted form would print it unchanged too. The
/// quoted form escapes everything a terminal could act on or hide: control characters such
/// as ESC, and the invisible and direction-changing format characters.
fn bare(c: char) -> bool {
    !c.is_whitespace()
        && !c.is_control()
        && !matches!(c, '"' | '=')
        // `'` is escaped in a quoted character but not in a quoted string.
        && (c == '\'' || c.escape_debug().len() == 1)
}

/// Text is printed bare when every character is [`bare`], and quoted and escaped (as Rust's
/// `Debug` does) otherwise. Text can come from outside the process (a device's event log, a
/// file name), so no value prints a control character raw.
impl fmt::Display for Val {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Val::Bool(b) => write!(f, "{b}"),
            Val::I64(n) => write!(f, "{n}"),
            Val::U64(n) => write!(f, "{n}"),
            Val::F64(x) => write!(f, "{}", (x * 1e3).round() / 1e3),
            Val::Str(s) => {
                if !s.is_empty() && s.chars().all(bare) {
                    f.write_str(s)
                } else {
                    write!(f, "{s:?}")
                }
            }
        }
    }
}

macro_rules! from_as {
    ($variant:ident, $as:ty: $($t:ty),*) => {
        $(impl From<$t> for Val {
            fn from(v: $t) -> Val {
                Val::$variant(v as $as)
            }
        })*
    };
}
from_as!(I64, i64: i8, i16, i32, i64, isize);
from_as!(U64, u64: u8, u16, u32, u64, usize);
from_as!(F64, f64: f32, f64);

impl From<bool> for Val {
    fn from(v: bool) -> Val {
        Val::Bool(v)
    }
}
impl From<&str> for Val {
    fn from(v: &str) -> Val {
        Val::Str(Cow::Owned(v.to_owned()))
    }
}
impl From<String> for Val {
    fn from(v: String) -> Val {
        Val::Str(Cow::Owned(v))
    }
}
impl From<&String> for Val {
    fn from(v: &String) -> Val {
        Val::Str(Cow::Owned(v.clone()))
    }
}
impl From<Cow<'static, str>> for Val {
    fn from(v: Cow<'static, str>) -> Val {
        Val::Str(v)
    }
}
impl From<std::net::SocketAddr> for Val {
    fn from(v: std::net::SocketAddr) -> Val {
        Val::Str(Cow::Owned(v.to_string()))
    }
}
impl From<&std::path::Path> for Val {
    fn from(v: &std::path::Path) -> Val {
        Val::Str(Cow::Owned(v.display().to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(s: &str) -> String {
        Val::from(s).to_string()
    }

    #[test]
    fn plain_text_is_bare_and_the_rest_is_quoted() {
        assert_eq!(shown("ok"), "ok");
        assert_eq!(shown("/var/lib/tb/a-b_c.ts"), "/var/lib/tb/a-b_c.ts");
        assert_eq!(shown("udp://239.1.1.1:5000"), "udp://239.1.1.1:5000");
        assert_eq!(shown("80.8\u{ba}F"), "80.8\u{ba}F");
        assert_eq!(shown("it's"), "it's");
        assert_eq!(shown(""), "\"\"");
        assert_eq!(shown("two words"), "\"two words\"");
        assert_eq!(shown("a=b"), "\"a=b\"");
        assert_eq!(shown("say\"hi\""), "\"say\\\"hi\\\"\"");
        assert_eq!(shown("a\\b"), "\"a\\\\b\"");
    }

    /// Text from the modulator's event log with an escape sequence and no whitespace reached
    /// the terminal raw: only whitespace, `"` and `=` made a value quoted.
    #[test]
    fn control_characters_never_print_raw() {
        let hostile = [
            "\u{1b}[2J\u{1b}[1;31mALARM",
            "x\u{1b}]0;title\u{7}",
            "a\u{0}b",
            "a\u{8}\u{8}b",
            "a\u{7f}b",
            "a\u{9b}31mb",
            "a\rb",
            "left\u{202e}thgir",
            "zero\u{200b}width",
        ];
        for s in hostile {
            let out = shown(s);
            assert!(out.starts_with('"') && out.ends_with('"'), "{out:?}");
            // What is left is visible ASCII: the escapes spell the characters out.
            assert!(out.chars().all(|c| c.is_ascii_graphic()), "{out:?}");
        }
        assert_eq!(shown("\u{1b}[2J"), "\"\\u{1b}[2J\"");
        // Every control character, alone and inside a word.
        for c in (0..=0x9fu32)
            .filter_map(char::from_u32)
            .filter(|c| c.is_control())
        {
            for s in [c.to_string(), format!("a{c}b")] {
                assert!(!shown(&s).contains(c), "{:?}", c);
            }
        }
    }
}
