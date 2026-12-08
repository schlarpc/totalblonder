//! The inputs' credentials the server makes (SPEC §13.5.1 `[input_secrets]`): an RTMP input's
//! stream key and an SRT input's passphrase, for an input whose key the host file does not
//! give. A credential is never part of the lineup, so an input added through the control API
//! had no key until someone edited the host file; now the server makes one when the input is
//! added, keeps it in a file of its own, and says it to whoever holds the API's token
//! (`GET /api/inputs/{id}/publish`), who may have a new one made (`POST
//! /api/inputs/{id}/key`).
//!
//! - **Where.** `input-secrets.toml` in the lineup file's directory (`[lineup] file`): the
//!   server's own, which only it writes, mode 0600. In the single-file mode there is none: the
//!   API changes nothing there, and every key is the host file's, as before.
//! - **Which.** A key of the host file's `[input_secrets]` wins: the server makes none for that
//!   input, and its own, if it had one, is dropped. Each RTMP and SRT input of the lineup that
//!   has none in the host file has one of the server's; a key of an input that is gone is
//!   dropped, so an input added again with the same id has a new one.
//! - **When.** Before each load of the plan, at a start and at each reload (`Host::made_secrets`
//!   carries them to the loader). A dry run and `--check` make none: an input that would need
//!   one has a stand-in that says so, unique to the input, never written.
//! - **What.** 24 bytes of the operating system's random source as unpadded base64url: 32
//!   characters, an SRT passphrase within SRT's 10 to 79, a stream key without characters a
//!   URL must escape.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The file's name, in the lineup file's directory.
pub const FILE_NAME: &str = "input-secrets.toml";

/// How [`fill`] may make keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Make {
    /// Made, written to the store, and kept from then on (a start, a reload).
    Keep,
    /// Not made: a stand-in for each one missing (a dry run, `--check`), never written.
    StandIn,
}

/// Where the server keeps the keys it makes for the joined configuration `joined`: beside its
/// lineup file, or nowhere (the single-file mode). The lineup file is the one the join's mark
/// names, else the host's `[lineup] file`: a step of a reload in steps is written from the
/// parsed tables, without the mark (until 2026-12-08 such a step found no store, and lost the
/// server's keys).
pub fn store_of(joined: &str) -> Option<PathBuf> {
    let (file, _) = crate::config::source::split(joined);
    let file = file.or_else(|| {
        toml::from_str::<toml::Table>(joined)
            .ok()?
            .get("lineup")?
            .get("file")?
            .as_str()
            .map(PathBuf::from)
    });
    file.map(|f| {
        f.parent()
            .map_or_else(|| PathBuf::from(FILE_NAME), |d| d.join(FILE_NAME))
    })
}

/// The keys in the store at `path` (none when it does not exist).
pub fn read(path: &Path) -> Result<BTreeMap<String, String>, String> {
    let named = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    match std::fs::read_to_string(path) {
        Ok(t) => toml::from_str(&t).map_err(|e| named(&e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(named(&e)),
    }
}

/// Writes the store at `path` whole (mode 0600, replaced atomically).
pub fn write(path: &Path, keys: &BTreeMap<String, String>) -> Result<(), String> {
    let mut text = String::from(
        "# The inputs' stream keys and passphrases the server made (SPEC §13.5.1), by input\n\
         # id. A key in the host file's [input_secrets] wins over the one here.\n",
    );
    text.push_str(&toml::to_string(keys).map_err(|e| e.to_string())?);
    crate::config::source::write_atomic(path, &text).map_err(|e| format!("{}: {e}", path.display()))
}

/// A new key: 24 random bytes as base64url (32 characters).
pub fn new_key() -> Result<String, String> {
    let mut b = [0u8; 24];
    getrandom::fill(&mut b).map_err(|e| e.to_string())?;
    Ok(crate::token::base64url(&b))
}

/// A stand-in for a key not made (a dry run): it names the input, unique to it, and is a
/// valid passphrase.
fn stand_in(id: &str) -> String {
    let h = id.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    });
    format!("made-when-applied-{h:016x}")
}

/// The RTMP and SRT inputs of `joined` that have no key in its host file's `[input_secrets]`.
fn needing(joined: &str) -> Vec<String> {
    let Ok(t) = toml::from_str::<toml::Table>(joined) else {
        return Vec::new();
    };
    let host = t.get("input_secrets").and_then(toml::Value::as_table);
    let mut ids = Vec::new();
    for kind in ["rtmp", "srt"] {
        let list = t
            .get("input")
            .and_then(|i| i.get(kind))
            .and_then(toml::Value::as_array);
        for e in list.into_iter().flatten() {
            if let Some(id) = e.get("id").and_then(toml::Value::as_str)
                && !host.is_some_and(|h| h.contains_key(id))
            {
                ids.push(id.to_owned());
            }
        }
    }
    ids
}

/// The keys the server gives the inputs of `joined` (for `Host::made_secrets`): the store's,
/// with one made for each RTMP and SRT input that has none there or in the host file, and
/// those of inputs that are gone (or whose key the host file gives) dropped; written back when
/// that changed it and `make` is [`Make::Keep`]. None in the single-file mode.
pub fn fill(joined: &str, make: Make) -> Result<BTreeMap<String, String>, String> {
    let Some(path) = store_of(joined) else {
        return Ok(BTreeMap::new());
    };
    let kept = read(&path)?;
    let mut out = BTreeMap::new();
    for id in needing(joined) {
        let k = match (kept.get(&id), make) {
            (Some(k), _) => k.clone(),
            (None, Make::Keep) => new_key()?,
            (None, Make::StandIn) => stand_in(&id),
        };
        out.insert(id, k);
    }
    if make == Make::Keep && out != kept {
        write(&path, &out)?;
    }
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests")]
mod tests {
    use super::*;

    fn joined(dir: &Path, host: &str, lineup: &str) -> String {
        crate::config::source::join(host, Some((&dir.join("lineup.toml"), lineup))).unwrap()
    }

    /// Each RTMP and SRT input without a key in the host file has one of the server's, kept in
    /// the store from then on, mode 0600; the host file's wins; an input gone loses its key; a
    /// dry run writes nothing and gives a stand-in; the single-file mode has none.
    #[test]
    fn the_server_makes_a_key_for_each_input_without_one() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join(FILE_NAME);
        let lineup = "[[input.rtmp]]\nid = \"r\"\n[[input.srt]]\nid = \"s\"\n\
                      [[input.udp]]\nid = \"u\"\nbind = \"0.0.0.0:5004\"\n";
        let j = joined(dir.path(), "", lineup);
        // a dry run: stand-ins, nothing written
        let dry = fill(&j, Make::StandIn).unwrap();
        assert!(dry["r"].starts_with("made-when-applied-") && dry["r"] != dry["s"]);
        assert!(!store.exists());
        // made and kept
        let made = fill(&j, Make::Keep).unwrap();
        assert_eq!(made.keys().collect::<Vec<_>>(), ["r", "s"]);
        assert_eq!(made["r"].len(), 32);
        assert_ne!(made["r"], made["s"]);
        assert_eq!(
            std::fs::metadata(&store).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fill(&j, Make::Keep).unwrap(),
            made,
            "the same keys at the next load"
        );
        assert_eq!(
            fill(&j, Make::StandIn).unwrap(),
            made,
            "a dry run takes the kept ones"
        );
        // the host file's key wins, and the server's is dropped
        let host = joined(dir.path(), "[input_secrets]\nr = \"mine\"\n", lineup);
        let k = fill(&host, Make::Keep).unwrap();
        assert_eq!(k.keys().collect::<Vec<_>>(), ["s"]);
        assert_eq!(read(&store).unwrap(), k);
        // gone: dropped
        assert!(
            fill(&joined(dir.path(), "", ""), Make::Keep)
                .unwrap()
                .is_empty()
        );
        assert!(read(&store).unwrap().is_empty());
        // the single-file mode: none
        assert!(fill(lineup, Make::Keep).unwrap().is_empty());
    }
}
