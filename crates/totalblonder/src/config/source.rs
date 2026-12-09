//! Where the configuration comes from (SPEC §13.5.1): the host file `--config` names, and,
//! when it has `[lineup] file`, the lineup file, which the server owns and writes for the
//! control API. Every key is in exactly one of the two: the lineup's top-level tables
//! ([`LINEUP_TABLES`]) in the lineup file, every other in the host file. The two texts are
//! joined as they are, the host file's first, with a mark between them
//! ([`super::error::LINEUP_MARK`]) by which an error names the lineup file and its own line;
//! the joined text is what `config::load_with` and the reload transaction take.
//!
//! A host file with no `[lineup]` table holds every key itself (the single-file mode): the
//! lineup is then read-only through the API.

use std::path::{Path, PathBuf};

use super::ConfigError;
use super::error::LINEUP_MARK;

/// The mark line's start, between the host file's text and the lineup file's.
pub const MARK: &str = LINEUP_MARK;

/// The top-level tables of the lineup: what goes on the air.
pub const LINEUP_TABLES: [&str; 8] = [
    "carrier",
    "defaults",
    "input",
    "guide",
    "statmux",
    "overload",
    "rating_system",
    "modulator_plan",
];

/// The configuration as read: the joined text and its parts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Read {
    /// The host file's text and the lineup's, joined: what the loader takes.
    pub text: String,
    /// The host file's text.
    pub host: String,
    /// The lineup file, when the host file names one.
    pub lineup: Option<LineupFile>,
    /// What the operator should know (a seed that differs from the lineup in use, which a
    /// reload says only when the seed itself changed: [`SeedState`]).
    pub notes: Vec<String>,
}

/// The seed of a lineup file that exists, beside it (SPEC §13.5.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedState {
    /// The seed's ETag ([`etag`] of its text): a reload says the seed differs only when this
    /// changed since the last.
    pub etag: String,
    /// Its lineup is not the lineup file's: compared parsed (keys and values), so a comment
    /// or the layout is no difference.
    pub differs: bool,
    /// The note that says so.
    pub note: String,
}

/// The lineup file of a host file that names one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineupFile {
    /// Where it is (`[lineup] file`).
    pub path: PathBuf,
    /// Its text (the seed's, or empty with no seed, when it does not exist: `seeded`).
    pub text: String,
    /// The seed (`[lineup] seed`), if the host file names one.
    pub seed: Option<PathBuf>,
    /// It does not exist, and `text` is what it is made from ([`make_seeded`]) once the
    /// configuration is taken: by a start that loads it, by a reload that is accepted.
    pub seeded: bool,
    /// It exists and the host file names a seed: the seed beside it.
    pub seed_state: Option<SeedState>,
}

/// `[lineup]` as the host file gives it, read before the loader runs.
#[derive(Debug, Default)]
struct Where {
    file: Option<PathBuf>,
    seed: Option<PathBuf>,
}

fn bare(message: impl Into<String>) -> ConfigError {
    ConfigError::bare(message)
}

fn where_of(host: &str) -> Result<Where, ConfigError> {
    // (a file that is not TOML: the loader says where, on the host text alone)
    let Ok(t) = toml::from_str::<toml::Table>(host) else {
        return Ok(Where::default());
    };
    let Some(l) = t.get("lineup").and_then(toml::Value::as_table) else {
        return Ok(Where::default());
    };
    let path = |k: &str| -> Result<Option<PathBuf>, ConfigError> {
        match l.get(k) {
            None => Ok(None),
            Some(toml::Value::String(s)) if Path::new(s).is_absolute() => {
                Ok(Some(PathBuf::from(s)))
            }
            Some(_) => Err(bare(format!("lineup.{k}: an absolute path"))),
        }
    };
    let w = Where {
        file: path("file")?,
        seed: path("seed")?,
    };
    if w.seed.is_some() && w.file.is_none() {
        return Err(bare("lineup.seed needs lineup.file"));
    }
    Ok(w)
}

/// The joined text of a host file and a lineup file (`lineup`: its name and its text;
/// `None`: the single-file mode, the host text as it is). Each file must hold only its own
/// top-level tables, and the lineup file no top-level value written inline (it would join
/// the host file's last table).
pub fn join(host: &str, lineup: Option<(&Path, &str)>) -> Result<String, ConfigError> {
    let Some((path, text)) = lineup else {
        return Ok(host.to_owned());
    };
    let name = path.display();
    let doc: toml_edit::DocumentMut = text.parse().map_err(|e: toml_edit::TomlError| {
        let at = e.span().map_or(String::new(), |r| {
            let before = &text[..r.start.min(text.len())];
            let line = before.matches('\n').count() + 1;
            let col = before.len() - before.rfind('\n').map_or(0, |i| i + 1) + 1;
            format!(" (line {line}, column {col} of {name})")
        });
        bare(format!("the lineup file{at}: {}", e.message()))
    })?;
    for (k, item) in doc.as_table().iter() {
        if !LINEUP_TABLES.contains(&k) {
            return Err(bare(format!(
                "{k} (in the lineup file {name}): belongs in the host file; the lineup file \
                 holds {}",
                LINEUP_TABLES.join(", ")
            )));
        }
        if item.is_value() {
            return Err(bare(format!(
                "{k} (in the lineup file {name}): written inline at the top of the file; \
                 write it as a table ([{k}] or [[{k}]])"
            )));
        }
    }
    if let Ok(t) = toml::from_str::<toml::Table>(host) {
        for k in t.keys() {
            if LINEUP_TABLES.contains(&k.as_str()) {
                return Err(bare(format!(
                    "{k}: belongs in the lineup file {:?}, not in the host file",
                    path.display().to_string()
                )));
            }
        }
    }
    let mut out = host.to_owned();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(LINEUP_MARK);
    out.push_str(&path.display().to_string());
    out.push('\n');
    out.push_str(text);
    Ok(out)
}

/// What reading the host file at `path` gives: the host file, its lineup file when it names
/// one (or the seed, when the lineup file does not exist: read only; [`make_seeded`] copies
/// it once the configuration is taken), joined. Nothing is written.
pub fn read(path: &Path) -> Result<Read, ConfigError> {
    let host =
        std::fs::read_to_string(path).map_err(|e| bare(format!("{}: {e}", path.display())))?;
    read_host(host)
}

/// [`read`] of a host file's text.
pub fn read_host(host: String) -> Result<Read, ConfigError> {
    let w = where_of(&host)?;
    let Some(file) = w.file else {
        return Ok(Read {
            text: host.clone(),
            host,
            lineup: None,
            notes: Vec::new(),
        });
    };
    let notes = Vec::new();
    let mut seeded = false;
    let mut seed_state = None;
    let seed_text = match &w.seed {
        Some(s) => Some(
            std::fs::read_to_string(s)
                .map_err(|e| bare(format!("lineup.seed {}: {e}", s.display())))?,
        ),
        None => None,
    };
    let text = match std::fs::read_to_string(&file) {
        Ok(t) => {
            if let (Some(s), Some(st)) = (&w.seed, &seed_text) {
                // (compared parsed: a comment or the layout is no difference)
                let differs = match (
                    toml::from_str::<toml::Table>(st),
                    toml::from_str::<toml::Table>(&t),
                ) {
                    (Ok(a), Ok(b)) => a != b,
                    _ => *st != t,
                };
                seed_state = Some(SeedState {
                    etag: etag(st),
                    differs,
                    note: format!(
                        "the seed {} differs from the lineup in use ({}): PUT the seed to \
                         /api/lineup to take it",
                        s.display(),
                        file.display()
                    ),
                });
            }
            t
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            seeded = true;
            seed_text.unwrap_or_default()
        }
        Err(e) => return Err(bare(format!("lineup.file {}: {e}", file.display()))),
    };
    let joined = join(&host, Some((&file, &text)))?;
    Ok(Read {
        text: joined,
        host,
        lineup: Some(LineupFile {
            path: file,
            text,
            seed: w.seed,
            seeded,
            seed_state,
        }),
        notes,
    })
}

/// Makes the lineup file of `read` from its seed (SPEC §13.5.1 `seed`), when it was missing
/// and `read` is taken: at a start that loads it, at a reload that is accepted (a refused or
/// invalid one makes nothing: it applies nothing). A file that appeared since is left as it
/// is. `Ok`: what the operator should know, if anything was made.
pub fn make_seeded(read: &Read) -> Result<Option<String>, String> {
    let Some(l) = read.lineup.as_ref().filter(|l| l.seeded) else {
        return Ok(None);
    };
    if l.path.exists() {
        return Ok(Some(format!(
            "the lineup file {} was made by someone else while this configuration was read: \
             left as it is",
            l.path.display()
        )));
    }
    write_atomic(&l.path, &l.text).map_err(|e| format!("lineup.file {}: {e}", l.path.display()))?;
    Ok(Some(match &l.seed {
        Some(s) => format!(
            "the lineup file {} was made from the seed {}",
            l.path.display(),
            s.display()
        ),
        None => format!(
            "the lineup file {} was made empty (no seed)",
            l.path.display()
        ),
    }))
}

/// Writes `text` to `path` so that a crash leaves the old file or the new one, never a part
/// (SPEC §13.5.5): a temporary file beside it, mode 0600, written and synced, renamed over
/// it, and the directory synced.
pub fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .map_or_else(|| "lineup".into(), |n| n.to_string_lossy().into_owned());
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let r = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        std::fs::File::open(dir)?.sync_all()
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// The lineup of a configuration text that has its lineup in the same file (the single-file
/// mode): its lineup tables, with their comments, as a lineup file would hold them.
pub fn lineup_of(text: &str) -> String {
    let Ok(mut doc) = text.parse::<toml_edit::DocumentMut>() else {
        return String::new();
    };
    let keys: Vec<String> = doc
        .as_table()
        .iter()
        .map(|(k, _)| k.to_owned())
        .filter(|k| !LINEUP_TABLES.contains(&k.as_str()))
        .collect();
    for k in keys {
        doc.as_table_mut().remove(&k);
    }
    doc.to_string()
}

/// A joined text's parts: the lineup file's name and text after the mark, or (no mark: the
/// single-file mode) no file and the lineup tables of the one file.
pub fn split(joined: &str) -> (Option<PathBuf>, String) {
    let mut at = 0;
    for line in joined.split_inclusive('\n') {
        if let Some(name) = line.strip_prefix(LINEUP_MARK) {
            return (
                Some(PathBuf::from(name.trim_end_matches('\n'))),
                joined[at + line.len()..].to_owned(),
            );
        }
        at += line.len();
    }
    (None, lineup_of(joined))
}

/// A text's ETag: a hash of its bytes (FNV-1a, 64 bits), quoted.
pub fn etag(text: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.as_bytes() {
        h = (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("\"{h:016x}\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROGRAM: &str = "[[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n\
                           [[carrier.program]]\nnumber = 1\nid = \"a\"\nshort_name = \"A\"\n\
                           virtual_channel = \"20.1\"\nsource_id = 1\n\
                           video = { format = \"480i\", max_kbps = 4000 }\n";

    fn host(dir: &Path, more: &str) -> String {
        format!(
            "[control]\nbind = \"127.0.0.1:0\"\n[lineup]\nfile = \"{}\"\n{more}",
            dir.join("lineup.toml").display()
        )
    }

    /// SPEC §13.5.1: the two files joined load as one file would; each key is in one of them
    /// only, and the loader's error names the lineup file and its own line.
    #[test]
    fn the_two_files_join_and_each_key_is_in_one() {
        let dir = tempfile::tempdir().unwrap();
        let h = host(dir.path(), "");
        std::fs::write(dir.path().join("lineup.toml"), PROGRAM).unwrap();
        let r = read_host(h.clone()).unwrap();
        let p = crate::config::load(&r.text).unwrap();
        assert_eq!(p.carriers.len(), 1);
        assert_eq!(p.lineup.file, Some(dir.path().join("lineup.toml")));
        assert_eq!(r.lineup.as_ref().unwrap().text, PROGRAM);
        assert_eq!(
            split(&r.text),
            (Some(dir.path().join("lineup.toml")), PROGRAM.into())
        );
        // a lineup key in the host file, a host key in the lineup file, a value inline
        let path = dir.path().join("lineup.toml");
        let lineup = Some((path.as_path(), PROGRAM));
        let e = join(&format!("{h}[statmux]\nenabled = true\n"), lineup).unwrap_err();
        assert!(
            e.to_string()
                .contains("statmux: belongs in the lineup file"),
            "{e}"
        );
        let e = join(&h, Some((&path, "[control]\nenabled = false\n"))).unwrap_err();
        assert!(e.to_string().contains("belongs in the host file"), "{e}");
        let e = join(&h, Some((&path, "guide = { length_h = 3 }\n"))).unwrap_err();
        assert!(e.to_string().contains("write it as a table"), "{e}");
        // an error in the lineup file: its line, its name
        let bad = PROGRAM.replace("max_kbps = 4000", "max_kbps = 1");
        let t = join(&h, Some((&path, &bad))).unwrap();
        let e = crate::config::load(&t).unwrap_err();
        assert_eq!(e.file.as_deref(), Some(path.display().to_string().as_str()));
        assert_eq!(e.at.map(|a| a.0), Some(10), "{e}");
        // the single-file mode: the text as it is, its lineup the lineup tables
        let one = format!("[control]\nbind = \"127.0.0.1:0\"\n{PROGRAM}");
        let r = read_host(one.clone()).unwrap();
        assert_eq!((r.text.as_str(), r.lineup), (one.as_str(), None));
        assert_eq!(split(&one), (None, PROGRAM.to_owned()));
    }

    /// The seed: read for a missing lineup file, copied to it only by [`make_seeded`] (a
    /// start, an accepted reload; never `--check`), not read for the lineup once the file
    /// exists, and said when it differs from the lineup in use.
    #[test]
    fn a_missing_lineup_file_is_made_from_the_seed() {
        let dir = tempfile::tempdir().unwrap();
        let seed = dir.path().join("seed.toml");
        std::fs::write(&seed, PROGRAM).unwrap();
        let h = host(dir.path(), &format!("seed = \"{}\"\n", seed.display()));
        let file = dir.path().join("lineup.toml");
        let r = read_host(h.clone()).unwrap();
        assert_eq!(r.lineup.as_ref().unwrap().text, PROGRAM);
        assert!(!file.exists(), "a read writes nothing");
        let note = make_seeded(&r).unwrap().unwrap();
        assert!(note.contains("made from the seed"), "{note}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), PROGRAM);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // the file is the API's: a seed that differs is said, not used; one that differs
        // only by a comment or its layout does not differ
        let r = read_host(h.clone()).unwrap();
        assert_eq!(
            r.lineup
                .as_ref()
                .unwrap()
                .seed_state
                .as_ref()
                .map(|s| s.differs),
            Some(false)
        );
        std::fs::write(
            &seed,
            format!("# a comment\n{}", PROGRAM.replace(" = ", "=")),
        )
        .unwrap();
        let r = read_host(h.clone()).unwrap();
        assert_eq!(
            r.lineup
                .as_ref()
                .unwrap()
                .seed_state
                .as_ref()
                .map(|s| s.differs),
            Some(false)
        );
        std::fs::write(&seed, "").unwrap();
        let r = read_host(h.clone()).unwrap();
        assert_eq!(make_seeded(&r), Ok(None));
        let l = r.lineup.unwrap();
        assert_eq!(l.text, PROGRAM);
        let st = l.seed_state.unwrap();
        assert!(
            st.differs && st.note.contains("differs from the lineup in use"),
            "{st:?}"
        );
        // no seed, no file: an empty lineup
        let h = host(&dir.path().join("none"), "");
        assert_eq!(read_host(h).unwrap().lineup.unwrap().text, "");
    }

    /// `[lineup] file_dirs`: a lineup file names paths only inside them; `[listen]`: an
    /// input listens only on a port the host has opened. The single-file mode has no fence.
    #[test]
    fn the_lineup_s_paths_and_ports_are_fenced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lineup.toml");
        let load = |host_more: &str, lineup: &str| {
            let h = host(dir.path(), host_more);
            crate::config::load(&join(&h, Some((&path, lineup))).unwrap()).map(|_| ())
        };
        let file = "[[input.file]]\nid = \"f\"\npath = \"/srv/media/x.ts\"\n";
        let e = load("", file).unwrap_err().to_string();
        assert!(
            e.contains("not inside an allowed directory (none given)"),
            "{e}"
        );
        assert!(e.contains("input.file.f.path"), "{e}");
        load("file_dirs = [\"/srv/media\"]\n", file).unwrap();
        let up = file.replace("/srv/media/x.ts", "/srv/media/../secret");
        assert!(load("file_dirs = [\"/srv/media\"]\n", &up).is_err());
        let sched = "[guide]\nschedule_file = \"/run/credentials/x\"\n";
        assert!(load("file_dirs = [\"/srv/media\"]\n", sched).is_err());
        let dest = PROGRAM.replace(
            "udp://239.1.1.1:5000",
            "file:/var/lib/totalblonder/state.json",
        );
        assert!(load("file_dirs = [\"/srv/media\"]\n", &dest).is_err());
        // a file input's subtitle files: inside, as its own path is
        let subs = |p: &str| format!("{file}subtitles = [ {{ path = \"{p}\" }} ]\n");
        let e = load("file_dirs = [\"/srv/media\"]\n", &subs("/etc/shadow"))
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("input.file.f.subtitles[1].path") && e.contains("not inside"),
            "{e}"
        );
        assert!(
            load(
                "file_dirs = [\"/srv/media\"]\n",
                &subs("/srv/media/../x.srt")
            )
            .is_err()
        );
        load("file_dirs = [\"/srv/media\"]\n", &subs("/srv/media/x.srt")).unwrap();
        // the single-file mode: the one file is the host's
        crate::config::load(file).unwrap();
        // the ports: a UDP input's among udp_ports, one input each, not the SRT listener's
        let udp = "[[input.udp]]\nid = \"u\"\nbind = \"0.0.0.0:5000\"\n";
        let e = load("[listen]\nudp_ports = [5001]\n", udp)
            .unwrap_err()
            .to_string();
        assert!(e.contains("port 5000 is not open"), "{e}");
        assert!(e.contains("input.udp.u.bind"), "{e}");
        load("[listen]\nudp_ports = [5000]\n", udp).unwrap();
        load("", udp).unwrap();
        let two = format!("{udp}[[input.udp]]\nid = \"v\"\nbind = \"127.0.0.1:5000\"\n");
        let e = load("", &two).unwrap_err().to_string();
        assert!(e.contains("port 5000 is input \"u\"'s"), "{e}");
        let srt = format!("{udp}[[input.srt]]\nid = \"s\"\n");
        let e = load("[listen]\nsrt = \"0.0.0.0:5000\"\n", &srt)
            .unwrap_err()
            .to_string();
        assert!(e.contains("the SRT listener's"), "{e}");
        load("", &srt).unwrap();
        // RTMP and SRT inputs are on the host's one listener of their kind
        let rtmp = "[[input.rtmp]]\nid = \"r\"\n[[input.rtmp]]\nid = \"q\"\n";
        let keys = "[input_secrets]\nr = \"k1\"\nq = \"k2\"\n";
        let h = host(
            dir.path(),
            &format!("[listen]\nrtmp = \"127.0.0.1:1936\"\n{keys}"),
        );
        let p = crate::config::load(&join(&h, Some((&path, rtmp))).unwrap()).unwrap();
        assert!(
            p.inputs
                .iter()
                .all(|i| matches!(i, crate::config::InputPlan::Rtmp { bind, .. }
            if *bind == "127.0.0.1:1936".parse().unwrap()))
        );
        let same = "[input_secrets]\nr = \"k\"\nq = \"k\"\n";
        let e = load(same, rtmp).unwrap_err().to_string();
        assert!(e.contains("same application and stream key"), "{e}");
    }

    /// The lineup file is replaced whole or not at all, and keeps no temporary file.
    #[test]
    fn the_lineup_file_is_written_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("lineup.toml");
        write_atomic(&p, "a").unwrap();
        write_atomic(&p, "b").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "b");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        assert!(write_atomic(&dir.path().join("no/such/dir/l.toml"), "x").is_err());
    }
}
