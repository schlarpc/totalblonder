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
    pub set_in: Option<String>,
    /// Line and column (1-based) of the value, or of the table that holds it.
    pub at: Option<(usize, usize)>,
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
        if let Some((l, c)) = self.at {
            detail.push(format!("line {l}, column {c}"));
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
            message: message.into(),
        }
    }
}

/// The start of each line of the file, for line and column numbers.
#[derive(Debug, Clone)]
pub(crate) struct Lines(Rc<[usize]>);

impl Lines {
    pub(crate) fn of(text: &str) -> Self {
        let starts: Vec<usize> = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        Lines(starts.into())
    }

    /// Line and column (1-based) of byte `pos`.
    pub(crate) fn at(&self, pos: usize) -> (usize, usize) {
        let line = self.0.partition_point(|&s| s <= pos).max(1);
        (line, pos - self.0[line - 1] + 1)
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
        ConfigError {
            key: self.key.clone(),
            service: self.service.clone(),
            set_in: self.set_in.map(str::to_owned),
            at: self.span.as_ref().map(|s| self.lines.at(s.start)),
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

/// The parser's error, with its line and column.
pub(crate) fn parse_error(lines: &Lines, e: &toml::de::Error) -> ConfigError {
    ConfigError {
        key: String::new(),
        service: None,
        set_in: None,
        at: e.span().map(|s| lines.at(s.start)),
        message: e.message().to_owned(),
    }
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
}
