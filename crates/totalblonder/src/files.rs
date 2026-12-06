//! Static files served from a directory (the virtual tuner's player, SPEC §13.6; the web UI,
//! SPEC §13.8): `/` is `index.html`; only a regular file whose real path is under the
//! directory's real path is served, so there is no listing, no traversal and no symbolic link
//! out; a path with an empty, `.` or `..` segment, a backslash, a NUL or a `%` (no
//! percent-decoding) is refused.

use std::path::Path;

/// Why a file is not served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The path is not one this serves (400).
    Bad,
    /// No such file under the directory, or not a regular file, or too large (404).
    NotFound,
}

/// The content type of a file, by its extension.
pub fn content_type(p: &Path) -> &'static str {
    match p.extension().and_then(|e| e.to_str()) {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript",
        Some("wasm") => "application/wasm",
        Some("css") => "text/css",
        Some("json" | "map") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// The file at request path `path` (it starts with `/`) under `dir`, at most `max` bytes: its
/// content type and its bytes.
pub fn find(dir: &Path, path: &str, max: u64) -> Result<(&'static str, Vec<u8>), Refused> {
    let rel = path.strip_prefix('/').ok_or(Refused::Bad)?;
    let rel = if rel.is_empty() { "index.html" } else { rel };
    if rel
        .split('/')
        .any(|seg| seg.is_empty() || seg == "." || seg == ".." || seg.contains(['\\', '\0', '%']))
    {
        return Err(Refused::Bad);
    }
    let (Ok(root), Ok(file)) = (
        std::fs::canonicalize(dir),
        std::fs::canonicalize(dir.join(rel)),
    ) else {
        return Err(Refused::NotFound);
    };
    if !file.starts_with(&root) {
        return Err(Refused::NotFound);
    }
    match std::fs::metadata(&file) {
        Ok(m) if m.is_file() && m.len() <= max => {}
        _ => return Err(Refused::NotFound),
    }
    std::fs::read(&file)
        .map(|b| (content_type(&file), b))
        .map_err(|_| Refused::NotFound)
}
