//! The control API's bearer token (SPEC §13.1): read from `[control] token_file`, or made
//! there at the first start.
//!
//! - The file exists: its text is the token, its trailing newline (`\n` or `\r\n`) taken off.
//!   An empty file, one that cannot be read, or one whose key is not text a header can carry
//!   (visible ASCII, no space) refuses the start, with the path in the error.
//! - It does not: 32 bytes from the operating system's random source (`getrandom`) are the
//!   token, written as unpadded base64url (RFC 4648 §5, 43 characters) and a newline. The
//!   directory is made first, mode 0700, where it is missing. The file is written whole under
//!   a name of its own (created new, mode 0600, synced) and then linked to its path, which
//!   fails when a file is there: no reader ever sees part of a token, and a file another
//!   process made meanwhile is kept and read, never replaced.
//!
//! The token is never logged and never formatted ([`Token`]'s `Debug` says only that it is
//! one); the server logs the file's path.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// The bytes of a token the server makes.
pub const BYTES: usize = 32;

/// The characters of a token the server makes: 32 bytes in unpadded base64url.
pub const CHARS: usize = (BYTES * 8).div_ceil(6);

/// The token the control API takes (`Authorization: Bearer <token>`).
#[derive(Clone, PartialEq, Eq)]
pub struct Token(String);

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Token(..)")
    }
}

impl Token {
    /// A token of `text` (a test's, or a file's once checked: [`Token::of_file`]).
    pub fn new(text: impl Into<String>) -> Token {
        Token(text.into())
    }

    /// The token's text, for a client that sends it (`totalblonder --reload` when it asks
    /// the control API). Never logged.
    pub fn secret(&self) -> &str {
        &self.0
    }

    /// Whether `given` is this token, compared in constant time: every byte of the two is
    /// looked at whatever the first difference, so the time an answer takes says nothing of
    /// how much of a guess was right. (The length is compared first; it is not a secret: a
    /// token the server makes is always [`CHARS`] long.)
    pub fn matches(&self, given: &[u8]) -> bool {
        let want = self.0.as_bytes();
        if want.len() != given.len() {
            return false;
        }
        let mut diff = 0u8;
        for (a, b) in want.iter().zip(given) {
            diff |= std::hint::black_box(a ^ b);
        }
        std::hint::black_box(diff) == 0
    }

    /// The token in `bytes`, a token file's whole content: the trailing newline taken off.
    /// `Err`: why it is not one.
    pub fn of_file(bytes: &[u8]) -> Result<Token, &'static str> {
        let text = std::str::from_utf8(bytes).map_err(|_| "it is not text")?;
        let text = text
            .strip_suffix('\n')
            .map(|t| t.strip_suffix('\r').unwrap_or(t))
            .unwrap_or(text);
        if text.is_empty() {
            return Err("it is empty");
        }
        if !text.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(
                "its key is not text a header can carry: visible ASCII only, no space, one line",
            );
        }
        Ok(Token(text.to_owned()))
    }
}

/// Bytes as unpadded base64url (RFC 4648 §5).
pub fn base64url(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = c
            .iter()
            .enumerate()
            .fold(0u32, |n, (k, b)| n | (u32::from(*b) << (16 - 8 * k)));
        for k in 0..=c.len() {
            out.push(char::from(A[((n >> (18 - 6 * k)) & 63) as usize]));
        }
    }
    out
}

/// The token of the file at `path`, made there first when there is none (the module
/// documentation has how). `Err`: why the server cannot start, the path named.
pub fn load_or_make(path: &Path) -> Result<Token, String> {
    let named = |why: &dyn std::fmt::Display| {
        format!(
            "[control] token_file {}: {why} (the control API's token: delete the file to have \
             the server make a new one, or write one of your own in it)",
            path.display()
        )
    };
    match std::fs::read(path) {
        Ok(bytes) => Token::of_file(&bytes).map_err(|e| named(&e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => match make(path) {
            Ok(t) => Ok(t),
            // (another process made it meanwhile: its token is the one)
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let bytes = std::fs::read(path).map_err(|e| named(&e))?;
                Token::of_file(&bytes).map_err(|e| named(&e))
            }
            Err(e) => Err(named(&format!("it does not exist and cannot be made: {e}"))),
        },
        Err(e) => Err(named(&e)),
    }
}

/// Makes a new token file at `path` (the module documentation has how). `AlreadyExists`:
/// a file is there.
fn make(path: &Path) -> std::io::Result<Token> {
    let mut key = [0u8; BYTES];
    getrandom::fill(&mut key).map_err(|e| std::io::Error::other(e.to_string()))?;
    let token = base64url(&key);
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_owned(),
        _ => PathBuf::from("."),
    };
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let name = path
        .file_name()
        .map_or_else(|| "api-token".into(), |n| n.to_string_lossy().into_owned());
    let temp = dir.join(format!(".{name}.{}.new", std::process::id()));
    let _ = std::fs::remove_file(&temp);
    let written = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        f.write_all(format!("{token}\n").as_bytes())?;
        f.sync_all()?;
        std::fs::hard_link(&temp, path)
    })();
    let _ = std::fs::remove_file(&temp);
    written?;
    if let Ok(d) = std::fs::File::open(&dir) {
        let _ = d.sync_all();
    }
    Ok(Token(token))
}

/// The default token file (`[control] token_file` not given): `totalblonder/api-token` in
/// `config_home`, the user's configuration directory (`$XDG_CONFIG_HOME`, else
/// `$HOME/.config`).
pub fn default_file(config_home: &Path) -> PathBuf {
    config_home.join("totalblonder").join("api-token")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// RFC 4648 §10's vectors, in the URL alphabet and without padding.
    #[test]
    fn base64url_of_the_rfc_vectors() {
        for (bytes, want) in [
            (&b""[..], ""),
            (b"f", "Zg"),
            (b"fo", "Zm8"),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg"),
            (b"fooba", "Zm9vYmE"),
            (b"foobar", "Zm9vYmFy"),
            (&[0xfb, 0xff, 0xbf], "-_-_"),
        ] {
            assert_eq!(base64url(bytes), want);
        }
        assert_eq!(base64url(&[0; BYTES]).len(), CHARS);
        assert_eq!(CHARS, 43);
    }

    /// Both ways: the token itself matches; a token one byte off anywhere, one longer or
    /// shorter, and nothing do not.
    #[test]
    fn a_token_matches_itself_only() {
        let t = Token::new("abcDEF-_123");
        assert!(t.matches(b"abcDEF-_123"));
        for wrong in [
            &b"abcDEF-_124"[..],
            b"bbcDEF-_123",
            b"abcDEF-_12",
            b"abcDEF-_1234",
            b"",
            b"ABCDEF-_123",
        ] {
            assert!(!t.matches(wrong), "{}", String::from_utf8_lossy(wrong));
        }
        assert_eq!(format!("{t:?}"), "Token(..)");
    }

    /// A file's token: its trailing newline (LF or CRLF) taken off, and nothing else; an
    /// empty file, one of a newline alone, one that is not UTF-8, and one with a space, a
    /// control character or a second line are refused.
    #[test]
    fn a_file_s_token() {
        for (bytes, want) in [(&b"abc\n"[..], "abc"), (b"abc\r\n", "abc"), (b"abc", "abc")] {
            assert_eq!(Token::of_file(bytes).unwrap(), Token::new(want));
        }
        for bad in [
            &b""[..],
            b"\n",
            b"\r\n",
            b"\xff\xfe",
            b"a b\n",
            b" abc\n",
            b"abc\n\n",
            b"abc\ndef\n",
            b"ab\tc",
            b"caf\xc3\xa9",
        ] {
            assert!(Token::of_file(bad).is_err(), "{bad:?}");
        }
    }

    /// No file: one is made, mode 0600 in a directory made 0700, holding 43 base64url
    /// characters and a newline; read again it gives the same token. Two starts make two
    /// different tokens. An existing file is kept as it is.
    #[test]
    fn a_token_file_is_made_once_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conf/totalblonder/api-token");
        let t = load_or_make(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let key = text.strip_suffix('\n').unwrap();
        assert_eq!(key.len(), CHARS);
        assert!(
            key.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "{key}"
        );
        assert!(t.matches(key.as_bytes()));
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        assert_eq!(mode(&dir.path().join("conf")), 0o700);
        // nothing else left in the directory
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
        // kept: read again, the same
        assert_eq!(load_or_make(&path).unwrap(), t);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        // another file, another token
        let other = load_or_make(&dir.path().join("other")).unwrap();
        assert_ne!(other, t);
        // a file of the operator's own is taken as it is
        std::fs::write(dir.path().join("own"), "my-own-token\n").unwrap();
        assert_eq!(
            load_or_make(&dir.path().join("own")).unwrap(),
            Token::new("my-own-token")
        );
    }

    /// An empty file, one that is not text, and one that cannot be read refuse the start,
    /// the path named; none is replaced.
    #[test]
    fn a_bad_token_file_refuses_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty");
        std::fs::write(&empty, "").unwrap();
        let e = load_or_make(&empty).unwrap_err();
        assert!(
            e.contains(&empty.display().to_string()) && e.contains("empty"),
            "{e}"
        );
        assert_eq!(std::fs::read(&empty).unwrap(), b"");
        let binary = dir.path().join("binary");
        std::fs::write(&binary, [0xff, 0x00, 0x10]).unwrap();
        let e = load_or_make(&binary).unwrap_err();
        assert!(e.contains("binary") && e.contains("not text"), "{e}");
        // a directory where the file should be
        let e = load_or_make(dir.path()).unwrap_err();
        assert!(e.contains(&dir.path().display().to_string()), "{e}");
    }
}
