//! Where a configuration error is: one mechanism for every rule. The loader carries a [`Loc`]
//! down the file (the key path, the program's service id, the value's place in the text), and
//! every error is made from one, so each names the full key, the service, the line and column,
//! and says what is legal and what to change.

use std::ops::Range;
use std::rc::Rc;

/// A configuration that cannot run: where, and why.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}", self.render())]
pub struct ConfigError {
    /// The full key (`carrier.2.program.1.audio[2].rate_kbps`); empty for the file as a whole.
    pub key: String,
    /// The program's service id, where the key is a program's.
    pub service: Option<String>,
    /// Where an inherited value is set (`[defaults]`, `carrier 2`), when not at `key` itself.
    pub set_in: Option<&'static str>,
    /// Line and column (1-based) of the value, or of the table that holds it.
    pub at: Option<(u32, u32)>,
    /// The file the line is in, when it is not the one `--config` names: the lineup file of
    /// a host file that has one (SPEC §13.5.1).
    pub file: Option<Box<str>>,
    /// What is wrong, what is legal, what to change.
    pub message: String,
}

impl ConfigError {
    fn render(&self) -> String {
        let mut s = self.key.clone();
        let mut detail = Vec::new();
        if let Some(svc) = &self.service {
            detail.push(format!("service {svc:?}"));
        }
        if let Some(o) = &self.set_in {
            detail.push(format!("set in {o}"));
        }
        match (self.at, &self.file) {
            (Some((l, c)), None) => detail.push(format!("line {l}, column {c}")),
            (Some((l, c)), Some(f)) => detail.push(format!("line {l}, column {c} of {f}")),
            (None, _) => {}
        }
        if !detail.is_empty() {
            if !s.is_empty() {
                s.push(' ');
            }
            s.push_str(&format!("({})", detail.join(", ")));
        }
        if s.is_empty() {
            self.message.clone()
        } else {
            format!("{s}: {}", self.message)
        }
    }

    /// An error of no particular place (`ExperimentPlan::from_file` and the like); the loader
    /// gives it its place ([`Loc::place`]).
    pub(crate) fn bare(message: impl Into<String>) -> Self {
        ConfigError {
            key: String::new(),
            service: None,
            set_in: None,
            at: None,
            file: None,
            message: message.into(),
        }
    }
}

/// The line that starts the lineup file's text in a host file joined with it
/// (`config::source::join`): the lines after it are the lineup file's, and an error there
/// names that file and its own line.
pub(crate) const LINEUP_MARK: &str = "# totalblonder: the lineup file ";

/// The start of each line of the file, for line and column numbers; and, for a host file
/// joined with its lineup file, where the lineup file's text begins ([`LINEUP_MARK`]).
#[derive(Debug, Clone)]
pub(crate) struct Lines(Rc<[usize]>, Option<(usize, Rc<str>)>);

impl Lines {
    pub(crate) fn of(text: &str) -> Self {
        let starts: Vec<usize> = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        // (the mark's line: the lineup file's first line is the next one)
        let mark = starts.iter().enumerate().find_map(|(k, &s)| {
            let line = text[s..].lines().next()?;
            let name = line.strip_prefix(LINEUP_MARK)?;
            Some((k + 1, Rc::from(name.trim())))
        });
        Lines(starts.into(), mark)
    }

    /// Line and column (1-based) of byte `pos`.
    pub(crate) fn at(&self, pos: usize) -> (usize, usize) {
        let line = self.0.partition_point(|&s| s <= pos).max(1);
        (line, pos - self.0[line - 1] + 1)
    }

    /// Line and column of byte `pos` in the file it is in: `None` for the file `--config`
    /// names, the lineup file's name after the mark.
    pub(crate) fn place(&self, pos: usize) -> ((usize, usize), Option<String>) {
        let (l, c) = self.at(pos);
        match &self.1 {
            Some((mark, name)) if l > *mark => ((l - mark, c), Some(name.to_string())),
            _ => ((l, c), None),
        }
    }
}

/// A place in the file: the key path, the service, the value's span.
#[derive(Debug, Clone)]
pub(crate) struct Loc {
    key: String,
    service: Option<String>,
    set_in: Option<&'static str>,
    span: Option<Range<usize>>,
    lines: Lines,
}

impl Loc {
    /// The file as a whole.
    pub(crate) fn root(lines: Lines) -> Self {
        Loc {
            key: String::new(),
            service: None,
            set_in: None,
            span: None,
            lines,
        }
    }

    /// `self.key` (a table's key, a carrier's id).
    pub(crate) fn key(&self, k: impl std::fmt::Display) -> Self {
        let key = if self.key.is_empty() {
            k.to_string()
        } else {
            format!("{}.{k}", self.key)
        };
        Loc {
            key,
            ..self.clone()
        }
    }

    /// The `i`-th element (1-based) of a list: `audio[2]`.
    pub(crate) fn nth(&self, i: usize) -> Self {
        Loc {
            key: format!("{}[{i}]", self.key),
            ..self.clone()
        }
    }

    /// The same place, its value at `span` in the text.
    pub(crate) fn at(&self, span: Range<usize>) -> Self {
        Loc {
            span: Some(span),
            ..self.clone()
        }
    }

    /// A key whose value has `span`.
    pub(crate) fn of<T>(&self, k: &str, v: &toml::Spanned<T>) -> Self {
        self.key(k).at(v.span())
    }

    /// The same place, inside the program of service `id`.
    pub(crate) fn service(&self, id: &str) -> Self {
        Loc {
            service: Some(id.to_owned()),
            ..self.clone()
        }
    }

    /// The same place, its value inherited from `origin` (`[defaults]`, `carrier 2`; empty:
    /// the program's own).
    pub(crate) fn set_in(&self, origin: &'static str) -> Self {
        Loc {
            set_in: (!origin.is_empty()).then_some(origin),
            ..self.clone()
        }
    }

    /// Where an inherited value is set, if elsewhere.
    pub(crate) fn origin(&self) -> Option<&'static str> {
        self.set_in
    }

    /// The key path.
    pub(crate) fn path(&self) -> &str {
        &self.key
    }

    /// An error here.
    pub(crate) fn err(&self, message: impl Into<String>) -> ConfigError {
        let place = self.span.as_ref().map(|s| self.lines.place(s.start));
        ConfigError {
            key: self.key.clone(),
            service: self.service.clone(),
            set_in: self.set_in,
            at: place.as_ref().map(|p| narrow(p.0)),
            file: place.and_then(|p| p.1).map(String::into_boxed_str),
            message: message.into(),
        }
    }

    /// An error from elsewhere (a crate's, `ExperimentPlan::from_file`'s), placed here unless
    /// it has a place already.
    pub(crate) fn place(&self, e: ConfigError) -> ConfigError {
        if e.key.is_empty() && e.at.is_none() {
            self.err(e.message)
        } else {
            e
        }
    }

    /// An error of a crate (`tb_psip`, `tb_eqam`, …), placed here.
    pub(crate) fn wrap(&self, e: impl std::fmt::Display) -> ConfigError {
        self.err(e.to_string())
    }
}

/// A line and column, as an error keeps them.
fn narrow((l, c): (usize, usize)) -> (u32, u32) {
    (
        u32::try_from(l).unwrap_or(u32::MAX),
        u32::try_from(c).unwrap_or(u32::MAX),
    )
}

/// Keys taken out of the format: how the parser names one (an unknown field among its table's
/// others), the key, and why it went. No alias is kept: a file that sets one is refused, the
/// key named as removed.
const REMOVED: [(&str, &str, &str, &str); 1] = [(
    "unknown field `mode`",
    "`level_dbmv`",
    "modulator_plan.mode",
    "removed (2026-12-08): the supervisor always writes the box back to the plan; pause it \
     to hold its writes (POST /api/modulator/pause)",
)];

/// The parser's error, with its line and column.
pub(crate) fn parse_error(lines: &Lines, e: &toml::de::Error) -> ConfigError {
    let place = e.span().map(|s| lines.place(s.start));
    let m = e.message();
    let removed = REMOVED
        .iter()
        .find(|(field, beside, _, _)| m.starts_with(field) && m.contains(beside));
    let (key, message) = match removed {
        Some((_, _, key, why)) => ((*key).to_owned(), (*why).to_owned()),
        None => (String::new(), plain(m)),
    };
    ConfigError {
        key,
        service: None,
        set_in: None,
        at: place.as_ref().map(|p| narrow(p.0)),
        file: place.and_then(|p| p.1).map(String::into_boxed_str),
        message,
    }
}

/// A message of the deserializer in the file's words: what a value must be, never a Rust
/// type (`expected u16` is "a whole number 0..=65535").
pub(crate) fn plain(m: &str) -> String {
    const WORDS: [(&str, &str); 14] = [
        ("expected u8", "expected a whole number 0..=255"),
        ("expected u16", "expected a whole number 0..=65535"),
        ("expected u32", "expected a whole number 0..=4294967295"),
        ("expected u64", "expected a whole number 0 or more"),
        ("expected usize", "expected a whole number 0 or more"),
        ("expected i8", "expected a whole number -128..=127"),
        ("expected i16", "expected a whole number -32768..=32767"),
        ("expected i32", "expected a whole number"),
        ("expected i64", "expected a whole number"),
        ("expected f32", "expected a number"),
        ("expected f64", "expected a number"),
        ("expected a sequence", "expected a list"),
        ("expected a map", "expected a table"),
        ("expected a boolean", "expected true or false"),
    ];
    let mut out = m.to_owned();
    for (rust, words) in WORDS {
        out = out.replace(rust, words);
    }
    // (`expected struct ProgramKeys`: a table)
    if let Some(i) = out.find("expected struct ") {
        let end = out[i..]
            .find(|c: char| !c.is_alphanumeric() && c != ' ' && c != '_')
            .map_or(out.len(), |e| i + e);
        out.replace_range(i..end, "expected a table");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_and_columns() {
        let l = Lines::of("a = 1\nbb = 2\n\nc");
        assert_eq!(l.at(0), (1, 1));
        assert_eq!(l.at(4), (1, 5));
        assert_eq!(l.at(6), (2, 1));
        assert_eq!(l.at(14), (4, 1));
        let loc = Loc::root(l)
            .key("carrier")
            .key(2)
            .key("audio")
            .nth(1)
            .at(6..8);
        let e = loc.service("news").err("bad");
        assert_eq!(
            e.to_string(),
            "carrier.2.audio[1] (service \"news\", line 2, column 1): bad"
        );
    }

    /// After the lineup file's mark, a line is the lineup file's, counted from its own start.
    #[test]
    fn a_line_of_the_lineup_file_names_it() {
        let text = format!("a = 1\n{LINEUP_MARK}/l.toml\nb = 2\nc = 3\n");
        let l = Lines::of(&text);
        assert_eq!(l.place(0), ((1, 1), None));
        let c = text.find("c =").unwrap();
        assert_eq!(l.place(c), ((2, 1), Some("/l.toml".to_owned())));
        let e = Loc::root(l).key("c").at(c..c + 1).err("bad");
        assert_eq!(e.to_string(), "c (line 2, column 1 of /l.toml): bad");
    }
}
