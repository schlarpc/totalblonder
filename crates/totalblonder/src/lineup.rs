//! The lineup through the control API (SPEC §13.5): `/api/lineup` and the key paths under it.
//!
//! A resource is a part of the lineup file, addressed by its key path; its JSON is that part's
//! TOML in another encoding. After an array of tables, a path segment selects one element: by
//! its id where the elements have one ([`id_key`]), else by its place, from 1. Reads are
//! served from the lineup the server runs ([`crate::reload::LineupNow`]) by the API's thread;
//! a write is made by the server's main thread ([`write`]): the lineup file's text with the
//! named part changed (`toml_edit`, so the rest of the file keeps its comments), the reload
//! transaction on the host file's text and the new lineup's, and the file written only when
//! the reload is accepted.

use std::path::Path;

use serde_json::{Map, Value as Json};
use toml_edit::{ArrayOfTables, DocumentMut, InlineTable, Item, Table, Value};

use crate::config::source;
use crate::reload::{LineupNow, Outcome, Reloader};

/// What a request does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// Reads the part.
    Get,
    /// Replaces the part (adds an element that does not exist).
    Put,
    /// A JSON merge patch (RFC 7396) of a table or an element.
    Patch,
    /// Appends an element to an array of tables.
    Post,
    /// Removes the part.
    Delete,
}

impl Method {
    /// The method of an HTTP request line.
    pub fn parse(m: &str) -> Option<Self> {
        Some(match m {
            "GET" => Method::Get,
            "PUT" => Method::Put,
            "PATCH" => Method::Patch,
            "POST" => Method::Post,
            "DELETE" => Method::Delete,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Put => "PUT",
            Method::Patch => "PATCH",
            Method::Post => "POST",
            Method::Delete => "DELETE",
        }
    }
}

/// A request under `/api/lineup`.
#[derive(Debug, Clone)]
pub struct Request {
    /// What it does.
    pub method: Method,
    /// The key path under `/api/lineup` (percent-decoded segments; empty: the whole lineup).
    pub path: Vec<String>,
    /// The body.
    pub body: Vec<u8>,
    /// The body is TOML (`Content-Type: application/toml`), for a whole lineup.
    pub toml: bool,
    /// `If-Match`, if given.
    pub if_match: Option<String>,
    /// `?dry_run=1`: planned, nothing applied or written.
    pub dry: bool,
}

/// An answer: the status line, the content type, the body, the lineup's ETag.
#[derive(Debug, Clone, PartialEq)]
pub struct Answer {
    /// `200 OK`, ….
    pub status: &'static str,
    /// The body's type.
    pub content_type: &'static str,
    /// The body.
    pub body: String,
    /// The lineup's ETag (`None`: not said).
    pub etag: Option<String>,
}

/// An error of the request itself: `{"error": {"code", "message"}}`.
fn error(status: &'static str, code: &str, message: impl Into<String>) -> Answer {
    Answer {
        status,
        content_type: "application/json",
        body: format!(
            "{}\n",
            serde_json::json!({ "error": { "code": code, "message": message.into() } })
        ),
        etag: None,
    }
}

/// The status of a reload's outcome (SPEC §13.4, §13.5.3).
pub fn status_of(o: Outcome) -> &'static str {
    match o {
        Outcome::Applied | Outcome::Unchanged | Outcome::Planned => "200 OK",
        Outcome::Started => "202 Accepted",
        Outcome::Refused => "409 Conflict",
        Outcome::Invalid => "422 Unprocessable Entity",
        Outcome::Failed => "500 Internal Server Error",
    }
}

/// The key whose value names an element of the array of tables `key`; `None`: the elements
/// are named by their place, from 1.
pub fn id_key(key: &str) -> Option<&'static str> {
    match key {
        "carrier" | "program" | "rtmp" | "udp" | "srt" | "hls" | "file" => Some("id"),
        "rating_system" => Some("name"),
        _ => None,
    }
}

/// The text of a TOML value as a path segment names it (`1`, `news`).
fn id_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.value().clone()),
        Value::Integer(i) => Some(i.value().to_string()),
        _ => None,
    }
}

// ------------------------------------------------------------------------------- TOML to JSON

/// A TOML item as JSON.
pub fn json_of_item(i: &Item) -> Json {
    match i {
        Item::None => Json::Null,
        Item::Value(v) => json_of_value(v),
        Item::Table(t) => json_of_table(t),
        Item::ArrayOfTables(a) => Json::Array(a.iter().map(json_of_table).collect()),
    }
}

fn json_of_table(t: &Table) -> Json {
    Json::Object(
        t.iter()
            .map(|(k, v)| (k.to_owned(), json_of_item(v)))
            .collect(),
    )
}

fn json_of_value(v: &Value) -> Json {
    match v {
        Value::String(s) => Json::String(s.value().clone()),
        Value::Integer(i) => Json::from(*i.value()),
        Value::Float(f) => {
            serde_json::Number::from_f64(*f.value()).map_or(Json::Null, Json::Number)
        }
        Value::Boolean(b) => Json::Bool(*b.value()),
        Value::Datetime(d) => Json::String(d.value().to_string()),
        Value::Array(a) => Json::Array(a.iter().map(json_of_value).collect()),
        Value::InlineTable(t) => Json::Object(
            t.iter()
                .map(|(k, v)| (k.to_owned(), json_of_value(v)))
                .collect(),
        ),
    }
}

// ------------------------------------------------------------------------------- JSON to TOML

/// A JSON value as an inline TOML value. `null` is not a TOML value.
fn value_of(j: &Json) -> Result<Value, String> {
    Ok(match j {
        Json::Null => {
            return Err(
                "null is not a TOML value: leave the key out (in a PATCH, null \
                        removes it)"
                    .into(),
            );
        }
        Json::Bool(b) => Value::from(*b),
        Json::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => Value::from(i),
            (None, Some(f)) if n.is_f64() => Value::from(f),
            _ => return Err(format!("{n}: out of TOML's integers")),
        },
        Json::String(s) => Value::from(s.as_str()),
        Json::Array(a) => {
            let mut arr = toml_edit::Array::new();
            for x in a {
                arr.push(value_of(x)?);
            }
            Value::Array(arr)
        }
        Json::Object(o) => {
            let mut t = InlineTable::new();
            for (k, v) in o {
                t.insert(k, value_of(v)?);
            }
            Value::InlineTable(t)
        }
    })
}

/// A JSON value as a TOML item: an object is a table, an array of objects an array of tables
/// (so the file reads as a person would write it), anything else a value.
fn item_of(j: &Json) -> Result<Item, String> {
    Ok(match j {
        Json::Object(o) => Item::Table(table_of(o)?),
        Json::Array(a) if !a.is_empty() && a.iter().all(Json::is_object) => {
            let mut t = ArrayOfTables::new();
            for x in a {
                if let Json::Object(o) = x {
                    t.push(table_of(o)?);
                }
            }
            Item::ArrayOfTables(t)
        }
        _ => Item::Value(value_of(j)?),
    })
}

fn table_of(o: &Map<String, Json>) -> Result<Table, String> {
    let mut t = Table::new();
    for (k, v) in o {
        t.insert(k, item_of(v)?);
    }
    Ok(t)
}

/// An inline table or an array of inline tables as a table or an array of tables, so that a
/// path goes into it.
fn normalize(i: &mut Item) {
    let it = std::mem::take(i);
    *i = match it {
        Item::Value(Value::InlineTable(t)) => Item::Table(t.into_table()),
        Item::Value(Value::Array(a))
            if !a.is_empty() && a.iter().all(|v| matches!(v, Value::InlineTable(_))) =>
        {
            let mut out = ArrayOfTables::new();
            for v in a {
                if let Value::InlineTable(t) = v {
                    out.push(t.into_table());
                }
            }
            Item::ArrayOfTables(out)
        }
        other => other,
    };
}

// --------------------------------------------------------------------------------- the paths

/// Why a request names nothing, or cannot be made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    status: &'static str,
    code: &'static str,
    message: String,
}

fn refuse(status: &'static str, code: &'static str, message: impl Into<String>) -> Refusal {
    Refusal {
        status,
        code,
        message: message.into(),
    }
}

/// A key path as a URL names it: its segments `/`-separated, a slash inside one (an id)
/// encoded.
fn url_of(path: &[&str]) -> String {
    path.iter()
        .map(|s| s.replace('%', "%25").replace('/', "%2F"))
        .collect::<Vec<_>>()
        .join("/")
}

fn not_found(path: &[&str]) -> Refusal {
    refuse(
        "404 Not Found",
        "not_found",
        format!("/api/lineup/{}: not in the lineup", url_of(path)),
    )
}

/// The element of the array `key` that `seg` names: its index.
fn element(key: &str, a: &ArrayOfTables, seg: &str) -> Option<usize> {
    match id_key(key) {
        Some(k) => a.iter().position(|t| {
            t.get(k)
                .and_then(Item::as_value)
                .and_then(id_text)
                .as_deref()
                == Some(seg)
        }),
        None => seg
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .filter(|n| *n < a.len()),
    }
}

/// The JSON at `path` of the lineup `doc` (GET).
pub fn get(doc: &Json, path: &[&str]) -> Result<Json, Refusal> {
    let mut at = doc;
    let mut key = "";
    let mut i = 0;
    while i < path.len() {
        let seg = path[i];
        match at {
            Json::Object(o) => {
                at = o.get(seg).ok_or_else(|| not_found(path))?;
                key = seg;
            }
            Json::Array(a) if a.iter().all(Json::is_object) => {
                let found = match id_key(key) {
                    Some(k) => a.iter().find(|e| match &e[k] {
                        Json::String(s) => s == seg,
                        Json::Number(n) => n.to_string() == seg,
                        _ => false,
                    }),
                    None => seg
                        .parse::<usize>()
                        .ok()
                        .and_then(|n| n.checked_sub(1))
                        .and_then(|n| a.get(n)),
                };
                at = found.ok_or_else(|| not_found(path))?;
            }
            _ => return Err(not_found(path)),
        }
        i += 1;
    }
    Ok(at.clone())
}

/// A change of the lineup at a key path.
#[derive(Debug, Clone)]
enum Op {
    Put(Json),
    Patch(Json),
    Post(Json),
    Delete,
}

/// Applies a JSON merge patch (RFC 7396) to `t`.
fn merge(t: &mut Table, patch: &Map<String, Json>) -> Result<(), String> {
    for (k, v) in patch {
        match v {
            Json::Null => {
                t.remove(k);
            }
            Json::Object(o) => {
                let sub = t.entry(k).or_insert_with(|| Item::Table(Table::new()));
                normalize(sub);
                match sub {
                    Item::Table(st) => merge(st, o)?,
                    other => *other = Item::Table(table_of(&strip_nulls(o))?),
                }
            }
            _ => {
                t.insert(k, item_of(v)?);
            }
        }
    }
    Ok(())
}

/// An object with its `null` members left out (a merge patch's new parts).
fn strip_nulls(o: &Map<String, Json>) -> Map<String, Json> {
    o.iter()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| {
            let v = match v {
                Json::Object(x) => Json::Object(strip_nulls(x)),
                v => v.clone(),
            };
            (k.clone(), v)
        })
        .collect()
}

/// The element `body` with its id agreeing with `seg`, the id the path names.
fn with_id(
    key: &str,
    mut body: Map<String, Json>,
    seg: &str,
) -> Result<Map<String, Json>, Refusal> {
    let Some(k) = id_key(key) else {
        return Ok(body);
    };
    let named = match body.get(k) {
        None => None,
        Some(Json::String(s)) => Some(s.clone()),
        Some(Json::Number(n)) => Some(n.to_string()),
        Some(_) => Some(String::new()),
    };
    match named {
        Some(n) if n == seg => Ok(body),
        Some(n) => Err(refuse(
            "422 Unprocessable Entity",
            "id_mismatch",
            format!("{k} = {n:?} in the body, {seg:?} in the path"),
        )),
        None => {
            let id = match seg.parse::<i64>() {
                Ok(i) if key == "carrier" => Json::from(i),
                _ => Json::String(seg.to_owned()),
            };
            body.insert(k.to_owned(), id);
            Ok(body)
        }
    }
}

fn object(j: &Json, what: &str) -> Result<Map<String, Json>, Refusal> {
    match j {
        Json::Object(o) => Ok(o.clone()),
        _ => Err(refuse(
            "400 Bad Request",
            "bad_body",
            format!("{what}: a JSON object"),
        )),
    }
}

fn bad(e: String) -> Refusal {
    refuse("400 Bad Request", "bad_body", e)
}

/// Applies `op` at `path` (from the lineup's root table `t`).
fn apply(t: &mut Table, path: &[&str], full: &[&str], op: &Op) -> Result<(), Refusal> {
    let (k, rest) = match path {
        [] => return Err(not_found(full)),
        [k, rest @ ..] => (*k, rest),
    };
    if rest.is_empty() {
        return apply_key(t, k, full, op);
    }
    if !t.contains_key(k) {
        // (a list's element, or anything to delete, must be there; a table on the way to a
        // key that is written is made)
        if matches!(op, Op::Delete) || id_key(k).is_some() {
            return Err(not_found(full));
        }
        t.insert(k, Item::Table(Table::new()));
    }
    let Some(item) = t.get_mut(k) else {
        return Err(not_found(full));
    };
    normalize(item);
    match item {
        Item::Table(sub) => apply(sub, rest, full, op),
        Item::ArrayOfTables(a) => {
            let (seg, rest2) = (rest[0], &rest[1..]);
            let at = element(k, a, seg);
            if rest2.is_empty() {
                return apply_element(k, a, at, seg, full, op);
            }
            let Some(n) = at else {
                return Err(not_found(full));
            };
            let Some(e) = a.get_mut(n) else {
                return Err(not_found(full));
            };
            apply(e, rest2, full, op)
        }
        _ => Err(refuse(
            "404 Not Found",
            "not_found",
            format!(
                "/api/lineup/{}: {k} is a value, not a table: address {k} itself",
                full.join("/")
            ),
        )),
    }
}

/// `op` on the key `k` of the table `t`.
fn apply_key(t: &mut Table, k: &str, full: &[&str], op: &Op) -> Result<(), Refusal> {
    match op {
        Op::Put(v) => {
            t.insert(k, item_of(v).map_err(bad)?);
        }
        Op::Patch(v) => match v {
            Json::Object(o) => {
                let sub = t.entry(k).or_insert_with(|| Item::Table(Table::new()));
                normalize(sub);
                match sub {
                    Item::Table(st) => merge(st, o).map_err(bad)?,
                    _ => {
                        return Err(refuse(
                            "405 Method Not Allowed",
                            "not_a_table",
                            format!("{k} is not a table: PUT it"),
                        ));
                    }
                }
            }
            _ => return Err(bad("a merge patch: a JSON object".into())),
        },
        Op::Post(v) => {
            let body = object(v, "the element")?;
            let item = t
                .entry(k)
                .or_insert_with(|| Item::ArrayOfTables(ArrayOfTables::new()));
            normalize(item);
            match item {
                Item::ArrayOfTables(a) => {
                    if let Some(idk) = id_key(k) {
                        let id = match body.get(idk) {
                            Some(Json::String(s)) => s.clone(),
                            Some(Json::Number(n)) => n.to_string(),
                            _ => {
                                return Err(refuse(
                                    "422 Unprocessable Entity",
                                    "id_needed",
                                    format!("a new element of {k} needs its {idk}"),
                                ));
                            }
                        };
                        if element(k, a, &id).is_some() {
                            return Err(refuse(
                                "409 Conflict",
                                "exists",
                                format!(
                                    "{k} {id} exists: PUT /api/lineup/{}/{id} replaces it",
                                    full.join("/")
                                ),
                            ));
                        }
                    }
                    a.push(table_of(&body).map_err(bad)?);
                }
                Item::Value(Value::Array(a)) if a.is_empty() => {
                    let mut out = ArrayOfTables::new();
                    out.push(table_of(&body).map_err(bad)?);
                    *item = Item::ArrayOfTables(out);
                }
                _ => {
                    return Err(refuse(
                        "405 Method Not Allowed",
                        "not_a_list",
                        format!("{k} is not a list of tables: PUT it"),
                    ));
                }
            }
        }
        Op::Delete => {
            if t.remove(k).is_none() {
                return Err(not_found(full));
            }
        }
    }
    Ok(())
}

/// `op` on the element `seg` (found at `at`) of the array of tables `a`, whose key is `k`.
fn apply_element(
    k: &str,
    a: &mut ArrayOfTables,
    at: Option<usize>,
    seg: &str,
    full: &[&str],
    op: &Op,
) -> Result<(), Refusal> {
    match (op, at) {
        (Op::Put(v), at) => {
            let body = with_id(k, object(v, "the element")?, seg)?;
            let t = table_of(&body).map_err(bad)?;
            match at {
                Some(n) => {
                    if let Some(e) = a.get_mut(n) {
                        *e = t;
                    }
                }
                // (an element by id that is not there is added; one by place must be)
                None if id_key(k).is_some() => a.push(t),
                None => return Err(not_found(full)),
            }
        }
        (Op::Patch(v), Some(n)) => {
            let o = object(v, "a merge patch")?;
            if let Some(idk) = id_key(k)
                && o.contains_key(idk)
            {
                with_id(k, o.clone(), seg)?;
            }
            if let Some(e) = a.get_mut(n) {
                merge(e, &o).map_err(bad)?;
            }
        }
        (Op::Delete, Some(n)) => {
            a.remove(n);
        }
        (Op::Post(_), _) => {
            return Err(refuse(
                "405 Method Not Allowed",
                "not_a_list",
                format!(
                    "POST to the list /api/lineup/{}",
                    full[..full.len() - 1].join("/")
                ),
            ));
        }
        (_, None) => return Err(not_found(full)),
    }
    Ok(())
}

/// The lineup text `text` with `req` made on it.
fn changed(text: &str, req: &Request) -> Result<String, Refusal> {
    let body = || -> Result<Json, Refusal> {
        serde_json::from_slice(&req.body)
            .map_err(|e| refuse("400 Bad Request", "bad_body", format!("not JSON: {e}")))
    };
    let path: Vec<&str> = req.path.iter().map(String::as_str).collect();
    if path.is_empty() {
        return match req.method {
            Method::Put if req.toml => {
                String::from_utf8(req.body.clone()).map_err(|_| bad("not UTF-8".into()))
            }
            Method::Put => {
                let o = object(&body()?, "a whole lineup")?;
                Ok(DocumentMut::from(table_of(&o).map_err(bad)?).to_string())
            }
            Method::Patch => {
                let o = object(&body()?, "a merge patch")?;
                let mut doc = parse(text)?;
                merge(doc.as_table_mut(), &o).map_err(bad)?;
                Ok(doc.to_string())
            }
            _ => Err(refuse(
                "405 Method Not Allowed",
                "method",
                format!(
                    "{} /api/lineup: GET, PUT or PATCH the whole lineup",
                    req.method.name()
                ),
            )),
        };
    }
    let op = match req.method {
        Method::Get => return Ok(text.to_owned()),
        Method::Put => Op::Put(body()?),
        Method::Patch => Op::Patch(body()?),
        Method::Post => Op::Post(body()?),
        Method::Delete => Op::Delete,
    };
    let mut doc = parse(text)?;
    apply(doc.as_table_mut(), &path, &path, &op)?;
    Ok(doc.to_string())
}

fn parse(text: &str) -> Result<DocumentMut, Refusal> {
    text.parse().map_err(|e: toml_edit::TomlError| {
        refuse(
            "409 Conflict",
            "lineup_unreadable",
            format!("the lineup that runs does not parse: {}", e.message()),
        )
    })
}

/// The lineup as JSON.
pub fn json_of(text: &str) -> Result<Json, String> {
    let doc: DocumentMut = text
        .parse()
        .map_err(|e: toml_edit::TomlError| e.to_string())?;
    Ok(json_of_table(doc.as_table()))
}

/// `GET` under `/api/lineup` of the lineup that runs (`toml`: the whole file as TOML).
pub fn read(now: &LineupNow, path: &[String], toml: bool) -> Answer {
    let etag = Some(source::etag(&now.text));
    if toml && path.is_empty() {
        return Answer {
            status: "200 OK",
            content_type: "application/toml",
            body: now.text.clone(),
            etag,
        };
    }
    let doc = match json_of(&now.text) {
        Ok(d) => d,
        Err(e) => return error("500 Internal Server Error", "lineup_unreadable", e),
    };
    let p: Vec<&str> = path.iter().map(String::as_str).collect();
    match get(&doc, &p) {
        Ok(j) => Answer {
            status: "200 OK",
            content_type: "application/json",
            body: format!("{j}\n"),
            etag,
        },
        Err(r) => error(r.status, r.code, r.message),
    }
}

/// A write under `/api/lineup` (SPEC §13.5.3), on the server's main thread: `reloader` runs
/// the reload transaction, `now` is the Unix time.
pub fn write(reloader: &mut Reloader, req: &Request, now: i64) -> Answer {
    let shared = reloader.lineup();
    let running = shared.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let label = format!(
        "{} /api/lineup{}{}",
        req.method.name(),
        if req.path.is_empty() { "" } else { "/" },
        req.path.join("/")
    );
    let Some(file) = running.file.clone() else {
        return error(
            "409 Conflict",
            "no_lineup_file",
            "the host file names no lineup file ([lineup] file): the lineup is in the host \
             file, which the server never writes; it is read-only through the API (SPEC \
             §13.5.1)",
        );
    };
    let etag = source::etag(&running.text);
    // 1. the file on disk must be the lineup that runs
    if let Some(e) = edited(&file, &running.text) {
        return e;
    }
    // 2. the precondition
    if let Some(m) = &req.if_match
        && m.trim() != "*"
        && !m.split(',').any(|x| x.trim() == etag)
    {
        return error(
            "412 Precondition Failed",
            "precondition_failed",
            format!("If-Match {m}: the lineup is {etag} now; read it again"),
        );
    }
    // 3. the new lineup
    let new_text = match changed(&running.text, req) {
        Ok(t) => t,
        Err(r) => return error(r.status, r.code, r.message),
    };
    // 4. the reload transaction, on the host file the server runs and the new lineup
    let read = source::join(&running.host, Some((&file, &new_text)))
        .map(|text| source::Read {
            text,
            host: running.host.clone(),
            lineup: Some(source::LineupFile {
                path: file.clone(),
                text: new_text.clone(),
                seed: None,
                seeded: false,
            }),
            notes: Vec::new(),
        })
        .map_err(|e| e.to_string());
    let report = if req.dry {
        reloader.dry_run_read(read, &label, now)
    } else {
        reloader.write_read(read, &label, now)
    };
    let accepted = !req.dry
        && matches!(
            report.result,
            Outcome::Applied | Outcome::Unchanged | Outcome::Started
        );
    // 5. the file, when the reload is accepted
    let mut status = status_of(report.result);
    let mut written = false;
    let mut problem = None;
    if accepted {
        if let Some(e) = edited(&file, &running.text) {
            problem = Some(("lineup_edited", e));
        } else {
            match source::write_atomic(&file, &new_text) {
                Ok(()) => written = true,
                Err(e) => {
                    problem = Some((
                        "lineup_not_written",
                        error(
                            "500 Internal Server Error",
                            "lineup_not_written",
                            format!("{}: {e}", file.display()),
                        ),
                    ));
                }
            }
        }
    }
    if let Some((code, e)) = &problem {
        shared.lock().unwrap_or_else(|e| e.into_inner()).unsaved = Some(format!(
            "the lineup that runs is not the file on disk ({code}): {}",
            file.display()
        ));
        status = e.status;
    }
    let after = if accepted { &new_text } else { &running.text };
    let mut doc = serde_json::json!({
        "report": report.json(),
        "etag": source::etag(after),
        "written": written,
    });
    if let Some((_, e)) = problem
        && let Ok(j) = serde_json::from_str::<Json>(&e.body)
    {
        doc["error"] = j["error"].clone();
    }
    Answer {
        status,
        content_type: "application/json",
        body: format!("{doc}\n"),
        etag: Some(source::etag(after)),
    }
}

/// Why `/healthz` is degraded by the configuration, asked each time: the files on disk are
/// not what runs (the lineup file edited and not reloaded, or missing; the host file
/// changed), with why the files' last reload was not applied when it was not; the lineup
/// applied and not written. `host` is the host file's path (`None`: not read).
pub fn health(
    lineup: crate::reload::SharedLineup,
    status: crate::reload::SharedStatus,
    host: Option<std::path::PathBuf>,
) -> crate::control::Health {
    std::sync::Arc::new(move || {
        let now = lineup.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let last = status.lock().unwrap_or_else(|e| e.into_inner()).degraded();
        let mut why = Vec::new();
        if let Some(u) = &now.unsaved {
            why.push(u.clone());
        }
        // (the joined text ends the host's with a newline: compared so)
        let line = |t: &str| {
            if t.is_empty() || t.ends_with('\n') {
                t.to_owned()
            } else {
                format!("{t}\n")
            }
        };
        let mut off = false;
        if let Some(h) = &host {
            match std::fs::read_to_string(h) {
                Ok(t) if line(&t) == line(&now.host) => {}
                Ok(_) => {
                    off = true;
                    why.push(format!(
                        "the host file {} is not the configuration that runs (reload it)",
                        h.display()
                    ));
                }
                Err(e) => {
                    off = true;
                    why.push(format!("the host file {}: {e}", h.display()));
                }
            }
        }
        if let Some(f) = &now.file
            && now.unsaved.is_none()
        {
            match std::fs::read_to_string(f) {
                Ok(t) if t == now.text => {}
                Ok(_) => {
                    off = true;
                    why.push(format!(
                        "the lineup file {} was edited and is not the lineup that runs (POST \
                         /api/reload takes it)",
                        f.display()
                    ));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    off = true;
                    why.push(format!(
                        "the lineup file {} is missing: the server runs the lineup it had (POST \
                         /api/reload makes the file from the seed; a PUT of the whole lineup \
                         writes it)",
                        f.display()
                    ));
                }
                Err(e) => {
                    off = true;
                    why.push(format!("the lineup file {}: {e}", f.display()));
                }
            }
        }
        // (the last reload's reason, while the files are not what runs, or when they are
        // not read)
        if let Some(l) = last
            && (off || host.is_none())
        {
            why.push(l);
        }
        (!why.is_empty()).then(|| why.join("; "))
    })
}

/// 409 `lineup_edited` when the lineup file on disk is not `running`.
fn edited(file: &Path, running: &str) -> Option<Answer> {
    match std::fs::read_to_string(file) {
        Ok(t) if t == running => None,
        Ok(_) => Some(error(
            "409 Conflict",
            "lineup_edited",
            format!(
                "{} was edited and is not the lineup that runs: reload it first (POST \
                 /api/reload), or PUT the whole lineup",
                file.display()
            ),
        )),
        Err(e) => Some(error(
            "409 Conflict",
            "lineup_edited",
            format!(
                "{}: {e} (a reload makes it again from the seed)",
                file.display()
            ),
        )),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]
mod tests {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::control::Registry;
    use crate::openapi_check::check_answer;

    const LINEUP: &str = "# the plant's lineup, kept by hand and by the API\n\
         [[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n\n\
         [[carrier.program]]\nnumber = 1\nid = \"a\"\nshort_name = \"A\"   # the name on the TV\n\
         virtual_channel = \"20.1\"\nsource_id = 1\nvideo = { format = \"480i\", max_kbps = 4000 }\n\n\
         [[input.rtmp]]\nid = \"studio\"\nbind = \"127.0.0.1:1935\"\n";

    /// A server's control API with a real reload transaction (no threads to apply to: the
    /// tables' changes apply, carriers and programs added are refused), on a host file with
    /// a lineup file.
    struct Server {
        addr: SocketAddr,
        dir: tempfile::TempDir,
        host: PathBuf,
        file: PathBuf,
        seed: PathBuf,
    }

    /// How a test's server is made.
    struct Opts {
        /// The host file names a lineup file (else the single-file mode).
        lineup_file: bool,
        /// The lineup file's text.
        lineup: &'static str,
        /// The seed's text (`[lineup] seed`), if any.
        seed: Option<&'static str>,
        /// The host is read from this machine at each reload (as the server does), not
        /// given.
        host_env: bool,
        /// The CPUs the control API's thread may run on (`None`: as the test's).
        api_cpus: Option<usize>,
    }

    const OPTS: Opts = Opts {
        lineup_file: true,
        lineup: LINEUP,
        seed: None,
        host_env: false,
        api_cpus: None,
    };

    fn server(lineup_file: bool) -> Server {
        server_with(Opts {
            lineup_file,
            ..OPTS
        })
    }

    fn server_with(o: Opts) -> Server {
        let dir = tempfile::tempdir().unwrap();
        let host = dir.path().join("config.toml");
        let file = dir.path().join("lineup.toml");
        let seed = dir.path().join("seed.toml");
        let mut host_text =
            "[tuning.gpu]\nkind = \"ref\"\n[input_secrets]\nstudio = \"sekrit-key\"\n".to_owned();
        if o.lineup_file {
            host_text += &format!("[lineup]\nfile = \"{}\"\n", file.display());
            if let Some(s) = o.seed {
                host_text += &format!("seed = \"{}\"\n", seed.display());
                std::fs::write(&seed, s).unwrap();
            }
            std::fs::write(&file, o.lineup).unwrap();
        } else {
            host_text += o.lineup;
        }
        std::fs::write(&host, &host_text).unwrap();
        let read = source::read(&host).unwrap();
        let plant = if o.host_env {
            crate::config::load_with(&read.text, &crate::config::Host::from_env()).unwrap()
        } else {
            crate::config::load(&read.text).unwrap()
        };
        // (the hub's and the audio thread's mailboxes, read by nobody: what they would apply
        // is not this test's)
        let (hub, hub_rx) = std::sync::mpsc::sync_channel(64);
        let (audio, audio_rx) = std::sync::mpsc::channel();
        let (car, car_rx) = std::sync::mpsc::sync_channel(64);
        std::mem::forget((hub_rx, audio_rx, car_rx));
        let c = &plant.carriers[0];
        let status = crate::reload::SharedStatus::default();
        let mut r = Reloader::new(
            read.text,
            plant.clone(),
            crate::reload::Targets {
                hub: Some(hub),
                tables: crate::tables::TablesMailbox::default(),
                priorities: std::collections::HashMap::new(),
                running: Arc::new(Mutex::new(plant.clone())),
                carriers: vec![(
                    c.id,
                    crate::on_air::CarrierTables::new(c, tb_psip::version::Versions::new()),
                )],
                audio: Some(crate::reload::AudioTargets {
                    tx: audio,
                    carriers: vec![crate::reload::AudioCarrier {
                        id: c.id,
                        tx: car,
                        stc0: 0,
                        flex: None,
                    }],
                    wiring: std::collections::HashMap::new(),
                    busy: std::collections::HashMap::new(),
                    pass_busy: std::collections::HashMap::new(),
                    removed: Vec::new(),
                }),
                inputs: None,
                factory: None,
                services: None,
                device: None,
                carrier_factory: None,
                table_joins: None,
                ended: Vec::new(),
            },
            crate::reload::ReloadStats::default(),
            status.clone(),
            1_800_000_000,
        );
        if !o.host_env {
            r.host = Some(crate::config::Host::default());
        }
        let mut reg = Registry::default();
        reg.set_lineup(r.lineup());
        // (`/healthz` as the server has it)
        reg.add_health(health(r.lineup(), status.clone(), Some(host.clone())));
        let r = Arc::new(Mutex::new(r));
        let (r1, r2, path) = (r.clone(), r, host.clone());
        reg.set_lineup_write(Arc::new(move |req| {
            Ok(write(&mut r1.lock().unwrap(), &req, 1_800_000_000))
        }));
        reg.set_reload(Arc::new(move |dry| {
            let mut r = r2.lock().unwrap();
            Ok(if dry {
                r.dry_run(&path, 1_800_000_000)
            } else {
                r.reload(&path, 1_800_000_000)
            })
        }));
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = free.local_addr().unwrap();
        drop(free);
        let reg = Arc::new(reg);
        // (the control API's thread takes the CPUs of the thread that starts it)
        let cpus = o.api_cpus;
        let serving = std::thread::spawn(move || {
            if let Some(n) = cpus {
                let all =
                    u32::try_from(std::thread::available_parallelism().unwrap().get()).unwrap();
                let off: Vec<u32> = (u32::try_from(n).unwrap()..all).collect();
                tb_sandbox::sched::keep_off(&off).unwrap();
            }
            crate::control::serve(addr, reg).unwrap()
        })
        .join()
        .unwrap();
        std::mem::forget(serving);
        Server {
            addr,
            dir,
            host,
            file,
            seed,
        }
    }

    /// One answer: the status code, the headers, the body.
    struct Got {
        code: u16,
        status: String,
        ctype: String,
        etag: Option<String>,
        body: String,
    }

    impl Got {
        fn json(&self) -> Json {
            serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
        }
    }

    impl Server {
        /// `method target` with `headers` and `body`; the answer, checked against the
        /// OpenAPI document under the route `template`.
        fn ask(&self, method: &str, target: &str, headers: &[(&str, &str)], body: &str) -> Got {
            let mut s = TcpStream::connect(self.addr).unwrap();
            let mut req = format!(
                "{method} {target} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n",
                body.len()
            );
            for (n, v) in headers {
                req.push_str(&format!("{n}: {v}\r\n"));
            }
            req.push_str("\r\n");
            s.write_all(req.as_bytes()).unwrap();
            s.write_all(body.as_bytes()).unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).unwrap();
            let (head, body) = out.split_once("\r\n\r\n").unwrap();
            let status = head.lines().next().unwrap()["HTTP/1.1 ".len()..].to_owned();
            let header = |n: &str| {
                head.lines()
                    .find_map(|l| l.strip_prefix(&format!("{n}: ")).map(str::to_owned))
            };
            let path = target.split('?').next().unwrap();
            let template = if path == "/api/lineup" || !path.starts_with("/api/lineup/") {
                path
            } else {
                "/api/lineup/{path}"
            };
            let got = Got {
                code: status[..3].parse().unwrap(),
                ctype: header("Content-Type").unwrap_or_default(),
                etag: header("ETag"),
                status,
                body: body.to_owned(),
            };
            // (an answer of the dispatch itself, to no route, is the document's description)
            if crate::control::ROUTES
                .iter()
                .any(|r| r.method == method && r.path == template)
            {
                check_answer(method, template, &got.status, &got.ctype, &got.body);
            }
            got
        }

        fn json(&self, method: &str, target: &str, body: &Json, more: &[(&str, &str)]) -> Got {
            let mut h = vec![("Content-Type", "application/json")];
            h.extend_from_slice(more);
            self.ask(method, target, &h, &body.to_string())
        }

        fn file(&self) -> String {
            std::fs::read_to_string(&self.file).unwrap()
        }
    }

    /// SPEC §13.5.2: the lineup and its parts read as JSON of the file's TOML, with the
    /// lineup's ETag; the whole file as TOML; never a credential.
    #[test]
    fn the_lineup_reads_as_its_file() {
        let s = server(true);
        let g = s.ask("GET", "/api/lineup", &[], "");
        assert_eq!(g.code, 200);
        let doc = g.json();
        assert_eq!(doc["carrier"][0]["program"][0]["short_name"], "A");
        assert_eq!(g.etag.as_deref(), Some(source::etag(LINEUP).as_str()));
        let t = s.ask("GET", "/api/lineup?format=toml", &[], "");
        assert_eq!(
            (t.ctype.as_str(), t.body.as_str()),
            ("application/toml", LINEUP)
        );
        let v = s.ask("GET", "/api/lineup/carrier/1/program/a/video", &[], "");
        assert_eq!(
            v.json(),
            serde_json::json!({ "format": "480i", "max_kbps": 4000 })
        );
        let n = s.ask("GET", "/api/lineup/carrier/1/program/a/short_name", &[], "");
        assert_eq!(n.json(), "A");
        assert_eq!(
            s.ask("GET", "/api/lineup/input/rtmp/studio", &[], "")
                .json()["id"],
            "studio"
        );
        for missing in [
            "/api/lineup/carrier/9",
            "/api/lineup/guide",
            "/api/lineup/carrier/1/x",
        ] {
            let g = s.ask("GET", missing, &[], "");
            assert_eq!(
                (g.code, g.json()["error"]["code"].as_str()),
                (404, Some("not_found"))
            );
        }
        // the credential is the host file's: nowhere in what the API reads
        for p in [
            "/api/lineup",
            "/api/lineup?format=toml",
            "/api/lineup/input",
        ] {
            assert!(!s.ask("GET", p, &[], "").body.contains("sekrit"), "{p}");
        }
        let o = s.ask("GET", "/api/openapi.json", &[], "");
        assert_eq!(o.json()["openapi"], "3.1.0");
    }

    /// SPEC §13.5.3: a write is a reload. Applied: the file is written with only the named
    /// part changed (the comments stay), the ETag moves; a stale If-Match is 412; refused
    /// and invalid writes change neither the server nor the file; a dry run writes nothing.
    #[test]
    fn a_write_is_a_reload_and_is_written_when_accepted() {
        let s = server(true);
        let etag0 = s.ask("GET", "/api/lineup", &[], "").etag.unwrap();
        // a name: a change of the tables, applied, written
        let g = s.json(
            "PATCH",
            "/api/lineup/carrier/1/program/a",
            &serde_json::json!({ "short_name": "NEWS" }),
            &[("If-Match", &etag0)],
        );
        assert_eq!(g.code, 200, "{}", g.body);
        let j = g.json();
        assert_eq!(
            (j["report"]["result"].as_str(), j["written"].as_bool()),
            (Some("applied"), Some(true))
        );
        assert!(
            j["report"]["keys"]
                .to_string()
                .contains("short_name (tables)"),
            "{j}"
        );
        let f = s.file();
        assert!(
            f.contains("short_name = \"NEWS\"") && f.contains("# the plant's lineup"),
            "{f}"
        );
        assert!(
            f.contains("video = { format = \"480i\", max_kbps = 4000 }"),
            "{f}"
        );
        assert_eq!(j["etag"].as_str(), Some(source::etag(&f).as_str()));
        assert_eq!(
            s.ask("GET", "/api/lineup", &[], "").etag.as_deref(),
            Some(source::etag(&f).as_str())
        );
        // the ETag the client read is gone
        let g = s.json(
            "PATCH",
            "/api/lineup/carrier/1/program/a",
            &serde_json::json!({ "short_name": "OLD" }),
            &[("If-Match", &etag0)],
        );
        assert_eq!(
            (g.code, g.json()["error"]["code"].as_str()),
            (412, Some("precondition_failed"))
        );
        assert_eq!(s.file(), f);
        // invalid: the loader's located error, in the lineup file
        let g = s.json(
            "PUT",
            "/api/lineup/carrier/1/program/a/video/max_kbps",
            &1.into(),
            &[],
        );
        assert_eq!(g.code, 422, "{}", g.body);
        let e = g.json()["report"]["error"].as_str().unwrap().to_owned();
        assert!(e.contains("max_kbps") && e.contains("lineup.toml"), "{e}");
        assert_eq!(s.file(), f);
        // refused: this server makes no carrier while it runs
        let c = serde_json::json!({ "id": 2, "destination": "udp://239.1.1.2:5000" });
        let g = s.json("POST", "/api/lineup/carrier", &c, &[]);
        assert_eq!(
            (g.code, g.json()["report"]["result"].as_str()),
            (409, Some("refused"))
        );
        assert_eq!((g.json()["written"].as_bool()), Some(false));
        assert_eq!(s.file(), f);
        // a dry run: planned, nothing written
        let g = s.json(
            "PATCH",
            "/api/lineup/carrier/1/program/a?dry_run=1",
            &serde_json::json!({ "long_name": "The News" }),
            &[],
        );
        assert_eq!(g.code, 200, "{}", g.body);
        assert_eq!(
            (
                g.json()["report"]["result"].as_str(),
                g.json()["written"].as_bool()
            ),
            (Some("planned"), Some(false))
        );
        assert_eq!(s.file(), f);
        // the id: taken, or not the path's
        let a = serde_json::json!({ "number": 2, "id": "a", "short_name": "A2",
            "virtual_channel": "20.2", "source_id": 2 });
        let g = s.json("POST", "/api/lineup/carrier/1/program", &a, &[]);
        assert_eq!(
            (g.code, g.json()["error"]["code"].as_str()),
            (409, Some("exists"))
        );
        let g = s.json("PUT", "/api/lineup/carrier/1/program/b", &a, &[]);
        assert_eq!(
            (g.code, g.json()["error"]["code"].as_str()),
            (422, Some("id_mismatch"))
        );
        // the host's keys and the credentials are not the lineup's
        let g = s.json(
            "PUT",
            "/api/lineup/input_secrets",
            &serde_json::json!({ "studio": "x" }),
            &[],
        );
        assert_eq!(g.code, 422, "{}", g.body);
        assert!(g.body.contains("belongs in the host file"), "{}", g.body);
        let g = s.json(
            "PATCH",
            "/api/lineup/tuning",
            &serde_json::json!({ "gpu": { "kind": "cuda" } }),
            &[],
        );
        assert_eq!(g.code, 422, "{}", g.body);
        assert_eq!(s.file(), f);
        // a key removed, back to its default; a table that is not there
        let g = s.ask(
            "DELETE",
            "/api/lineup/carrier/1/program/a/short_name",
            &[],
            "",
        );
        assert_eq!(g.code, 422, "short_name is required: {}", g.body);
        assert_eq!(s.ask("DELETE", "/api/lineup/guide", &[], "").code, 404);
        // a method the path does not take
        let g = s.ask(
            "POST",
            "/api/lineup",
            &[("Content-Type", "application/json")],
            "{}",
        );
        assert_eq!(g.code, 405);
        let _ = (&s.dir, &s.host);
    }

    /// SPEC §13.5.3: an edit of the file not yet reloaded makes every write 409 until it is
    /// reloaded; the whole lineup is PUT as TOML, comments and all.
    #[test]
    fn a_hand_edit_is_reloaded_before_the_api_writes() {
        let s = server(true);
        let edited = LINEUP.replace("\"A\"", "\"HAND\"");
        std::fs::write(&s.file, &edited).unwrap();
        let p = serde_json::json!({ "long_name": "x" });
        let g = s.json("PATCH", "/api/lineup/carrier/1/program/a", &p, &[]);
        assert_eq!(
            (g.code, g.json()["error"]["code"].as_str()),
            (409, Some("lineup_edited"))
        );
        assert_eq!(s.file(), edited);
        let r = s.ask("POST", "/api/reload", &[], "");
        assert_eq!(r.code, 200, "{}", r.body);
        let g = s.json("PATCH", "/api/lineup/carrier/1/program/a", &p, &[]);
        assert_eq!(g.code, 200, "{}", g.body);
        assert!(s.file().contains("HAND") && s.file().contains("long_name = \"x\""));
        // the whole lineup as TOML: the file is the body, byte for byte
        let whole = LINEUP.replace("\"A\"", "\"WHOLE\"") + "# a comment at the end\n";
        let g = s.ask(
            "PUT",
            "/api/lineup",
            &[("Content-Type", "application/toml")],
            &whole,
        );
        assert_eq!(g.code, 200, "{}", g.body);
        assert_eq!(s.file(), whole);
        // a part as TOML: refused
        let g = s.ask(
            "PUT",
            "/api/lineup/guide",
            &[("Content-Type", "application/toml")],
            "length_h = 3",
        );
        assert_eq!(g.code, 415);
    }

    /// SPEC §13.5.1: a host file without [lineup] holds the lineup itself; the API reads it
    /// (its lineup tables only) and writes nothing.
    #[test]
    fn the_single_file_mode_is_read_only() {
        let s = server(false);
        let g = s.ask("GET", "/api/lineup", &[], "");
        assert_eq!(g.code, 200);
        assert!(g.json().get("tuning").is_none() && g.json().get("input_secrets").is_none());
        assert_eq!(g.json()["carrier"][0]["id"], 1);
        let g = s.json(
            "PATCH",
            "/api/lineup/statmux",
            &serde_json::json!({ "enabled": true }),
            &[],
        );
        assert_eq!(
            (g.code, g.json()["error"]["code"].as_str()),
            (409, Some("no_lineup_file"))
        );
    }

    /// JSON to TOML and back: a number keeps its kind (a weight written as 2 is the float
    /// the loader takes), a list of objects is a list of tables, null is no value.
    #[test]
    fn json_and_toml_are_one_model() {
        let j = serde_json::json!({ "a": 1, "b": 1.5, "c": [ { "x": 1 } ], "d": [1, 2], "e": { "f": true } });
        let t = DocumentMut::from(table_of(j.as_object().unwrap()).unwrap()).to_string();
        assert_eq!(json_of(&t).unwrap(), j);
        assert!(t.contains("[[c]]") && t.contains("[e]"), "{t}");
        assert!(value_of(&Json::Null).is_err());
        let s = server(true);
        let g = s.json(
            "PATCH",
            "/api/lineup/carrier/1/program/a/video",
            &serde_json::json!({ "weight": 2 }),
            &[],
        );
        assert_eq!(g.code, 200, "{}", g.body);
    }

    fn code_of(g: &Got) -> (u16, Option<String>) {
        let c = serde_json::from_str::<Json>(&g.body)
            .ok()
            .and_then(|j| j["error"]["code"].as_str().map(str::to_owned));
        (g.code, c)
    }

    fn result_of(g: &Got) -> (u16, String, bool) {
        let j = g.json();
        (
            g.code,
            j["report"]["result"].as_str().unwrap_or("").to_owned(),
            j["written"].as_bool().unwrap_or(false),
        )
    }

    /// Finding 1 of the review of 2026-12-06 (SPEC §13.5.3 "Dry run"): a dry run is asked
    /// for exactly one way, and a query the route does not know is refused, never ignored:
    /// `?dry_run=true`, a bare `?dry_run`, `?dry_run=yes`, `?dryrun=1` and `?DRY_RUN=1` all
    /// applied the change for real. `1`/`true` is a dry run, `0`/`false` is not, anything
    /// else is 400 and changes nothing; so is a key the route does not take, and `format`
    /// with a value it does not have or on a route that has no other format.
    #[test]
    fn a_dry_run_is_asked_one_way_and_a_query_is_never_ignored() {
        let s = server(true);
        let p = serde_json::json!({ "short_name": "X" });
        let target = |q: &str| format!("/api/lineup/carrier/1/program/a?{q}");
        for q in ["dry_run=1", "dry_run=true"] {
            let g = s.json("PATCH", &target(q), &p, &[]);
            assert_eq!(result_of(&g), (200, "planned".into(), false), "{q}");
            assert_eq!(s.file(), LINEUP, "{q}");
        }
        for q in [
            "dry_run",
            "dry_run=yes",
            "dryrun=1",
            "DRY_RUN=1",
            "dry_run=1&dry_run=0",
            "x=1",
        ] {
            let g = s.json("PATCH", &target(q), &p, &[]);
            assert_eq!(
                code_of(&g),
                (400, Some("bad_query".into())),
                "{q}: {}",
                g.body
            );
            assert!(
                g.json()["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("dry_run"),
                "{q}: the message names what the route takes: {}",
                g.body
            );
            assert_eq!(s.file(), LINEUP, "{q}: nothing applied");
        }
        for q in ["format=xml", "format=TOML"] {
            let g = s.ask("GET", &format!("/api/lineup?{q}"), &[], "");
            assert_eq!(code_of(&g), (400, Some("bad_query".into())), "{q}");
        }
        assert_eq!(s.ask("GET", "/api/lineup?format=json", &[], "").code, 200);
        let g = s.ask("GET", "/api/lineup/carrier/1?format=toml", &[], "");
        assert_eq!(code_of(&g), (400, Some("bad_query".into())), "{}", g.body);
        let g = s.ask("POST", "/api/reload?dry_run=yes", &[], "");
        assert_eq!(code_of(&g), (400, Some("bad_query".into())), "{}", g.body);
        // (a file changed by hand: a dry run of its reload plans it, applies nothing)
        std::fs::write(&s.file, LINEUP.replace("\"A\"", "\"HAND\"")).unwrap();
        let g = s.ask("POST", "/api/reload?dry_run=true", &[], "");
        assert_eq!(g.json()["result"], "planned", "{}", g.body);
        std::fs::write(&s.file, LINEUP).unwrap();
        let g = s.ask("GET", "/api/state?verbose=1", &[], "");
        assert_eq!(code_of(&g), (400, Some("bad_query".into())), "{}", g.body);
        // `0`/`false`: not a dry run
        let g = s.json("PATCH", &target("dry_run=false"), &p, &[]);
        assert_eq!(result_of(&g), (200, "applied".into(), true), "{}", g.body);
    }

    /// Finding 2 (SPEC §13.5.3, §13.4): a write the reload refuses or finds invalid changes
    /// neither the server nor the file, so `/healthz` stays `ok` (it said "the
    /// configuration file's last reload was invalid"). And the other way: `/healthz` is
    /// degraded while the lineup file on disk is not the lineup that runs, edited or gone
    /// (both said `ok`).
    #[test]
    fn health_says_whether_the_files_are_what_runs() {
        let s = server(true);
        let health = || s.ask("GET", "/healthz", &[], "").body;
        let g = s.json(
            "PUT",
            "/api/lineup/carrier/1/program/a/video/max_kbps",
            &1.into(),
            &[],
        );
        assert_eq!(g.code, 422, "{}", g.body);
        assert_eq!(health(), "ok\n", "an invalid write changed nothing");
        let c = serde_json::json!({ "id": 2, "destination": "udp://239.1.1.2:5000" });
        assert_eq!(s.json("POST", "/api/lineup/carrier", &c, &[]).code, 409);
        assert_eq!(health(), "ok\n", "a refused write changed nothing");
        // edited and not reloaded
        std::fs::write(&s.file, LINEUP.replace("\"A\"", "\"HAND\"")).unwrap();
        let h = health();
        assert!(
            h.starts_with("degraded: ") && h.contains("lineup.toml") && h.contains("edited"),
            "{h}"
        );
        std::fs::write(&s.file, LINEUP).unwrap();
        assert_eq!(health(), "ok\n");
        // gone
        std::fs::remove_file(&s.file).unwrap();
        let h = health();
        assert!(
            h.starts_with("degraded: ") && h.contains("lineup.toml") && h.contains("missing"),
            "{h}"
        );
    }

    /// Finding 3 (SPEC §13.5.5): a write whose lineup is the one that runs writes nothing:
    /// the whole lineup PUT back as GET gave it, a part PUT back, an empty merge patch. The
    /// file keeps its bytes (and its comments), the ETag stays, `written` is false.
    #[test]
    #[ignore = "finding 3 (2026-12-06): a write that changes nothing rewrites the file"]
    fn a_write_that_changes_nothing_writes_nothing() {
        let s = server(true);
        let g = s.ask("GET", "/api/lineup", &[], "");
        let etag = g.etag.clone().unwrap();
        let w = s.ask(
            "PUT",
            "/api/lineup",
            &[("Content-Type", "application/json")],
            &g.body,
        );
        assert_eq!(
            result_of(&w),
            (200, "unchanged".into(), false),
            "{}",
            w.body
        );
        assert_eq!(w.etag.as_deref(), Some(etag.as_str()));
        assert_eq!(w.json()["etag"].as_str(), Some(etag.as_str()));
        assert_eq!(s.file(), LINEUP);
        let part = "/api/lineup/carrier/1/program/a";
        let g = s.ask("GET", part, &[], "");
        let w = s.ask(
            "PUT",
            part,
            &[("Content-Type", "application/json")],
            &g.body,
        );
        assert_eq!(
            result_of(&w),
            (200, "unchanged".into(), false),
            "{}",
            w.body
        );
        assert_eq!(s.file(), LINEUP);
        let w = s.json("PATCH", "/api/lineup", &serde_json::json!({}), &[]);
        assert_eq!(
            result_of(&w),
            (200, "unchanged".into(), false),
            "{}",
            w.body
        );
        assert_eq!(s.file(), LINEUP);
    }

    /// A lineup file as a person lays it out: comments, an indented program, an inline
    /// table, keys in their own order.
    const LAYOUT: &str = "# the plant's lineup\n\n\
         [[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"   # the modulator's port 1\n\n\
         \x20 # the news, at six\n\
         \x20 [[carrier.program]]\n\
         \x20 id = \"a\"\n\
         \x20 number = 1\n\
         \x20 short_name = \"A\"   # the name on the TV\n\
         \x20 virtual_channel = \"20.1\"\n\
         \x20 source_id = 1\n\
         \x20 video = { format = \"480i\", max_kbps = 4000 }\n\n\
         # where the studio pushes\n\
         [[input.rtmp]]\nid = \"studio\"\nbind = \"127.0.0.1:1935\"\n";

    /// Finding 4 (SPEC §13.5.5 "Comments and layout survive"): a JSON write is made on the
    /// parsed file as the least change that gives the new lineup. A whole-lineup PUT or a
    /// merge patch of the root that changes one value changes that value only (its comment
    /// stays); a new key goes in its place by the schema's order, indented as its
    /// neighbors; an inline table stays inline.
    #[test]
    #[ignore = "finding 4 (2026-12-06): a JSON PUT of the lineup rewrites the whole file"]
    fn a_json_write_keeps_the_file_s_layout() {
        let s = server_with(Opts {
            lineup: LAYOUT,
            ..OPTS
        });
        let mut doc = s.ask("GET", "/api/lineup", &[], "").json();
        doc["carrier"][0]["program"][0]["short_name"] = "B".into();
        let w = s.json("PUT", "/api/lineup", &doc, &[]);
        assert_eq!(result_of(&w), (200, "applied".into(), true), "{}", w.body);
        assert_eq!(s.file(), LAYOUT.replace("\"A\"", "\"B\""));
        // a merge patch of the root: lists are replaced whole, and still only C changes
        doc["carrier"][0]["program"][0]["short_name"] = "C".into();
        let p = serde_json::json!({ "carrier": doc["carrier"] });
        let w = s.json("PATCH", "/api/lineup", &p, &[]);
        assert_eq!(result_of(&w), (200, "applied".into(), true), "{}", w.body);
        assert_eq!(s.file(), LAYOUT.replace("\"A\"", "\"C\""));
        // a new key: after short_name (the schema's order), indented as the program is
        let w = s.json(
            "PATCH",
            "/api/lineup/carrier/1/program/a",
            &serde_json::json!({ "long_name": "The News" }),
            &[],
        );
        assert_eq!(result_of(&w), (200, "applied".into(), true), "{}", w.body);
        assert_eq!(
            s.file(),
            LAYOUT.replace(
                "short_name = \"A\"   # the name on the TV\n",
                "short_name = \"C\"   # the name on the TV\n  long_name = \"The News\"\n"
            )
        );
        // an inline table stays inline
        let w = s.json(
            "PATCH",
            "/api/lineup/carrier/1/program/a/video",
            &serde_json::json!({ "max_kbps": 5000 }),
            &[],
        );
        assert_eq!(result_of(&w), (200, "applied".into(), true), "{}", w.body);
        assert!(
            s.file()
                .contains("  video = { format = \"480i\", max_kbps = 5000 }\n"),
            "{}",
            s.file()
        );
    }

    /// Finding 5 (SPEC §13.5.1 `seed`, §13.4): a reload that is refused applies nothing, and
    /// so makes no lineup file from the seed either; an accepted one does.
    #[test]
    fn a_refused_reload_makes_no_lineup_file() {
        // (a seed with a carrier more: a carrier added is refused by this server)
        const MORE: &str = "[[carrier]]\nid = 2\ndestination = \"udp://239.1.1.2:5000\"\n";
        let seed: &'static str = Box::leak(format!("{LINEUP}{MORE}").into_boxed_str());
        let s = server_with(Opts {
            seed: Some(seed),
            ..OPTS
        });
        std::fs::remove_file(&s.file).unwrap();
        let r = s.ask("POST", "/api/reload", &[], "");
        assert_eq!(r.json()["result"], "refused", "{}", r.body);
        assert!(!s.file.exists(), "a refused reload wrote the lineup file");
        // the seed the server can take: made at the reload that takes it
        std::fs::write(&s.seed, LINEUP).unwrap();
        let r = s.ask("POST", "/api/reload", &[], "");
        assert_eq!(r.json()["result"], "unchanged", "{}", r.body);
        assert_eq!(s.file(), LINEUP);
    }

    /// Finding 6 (SPEC §13.5.3 step 1, and the error's own words): after a hand edit that is
    /// not reloaded, the whole lineup may be PUT with `If-Match` the ETag of the lineup that
    /// runs, and replaces both; without `If-Match`, or for a part, the write is 409
    /// `lineup_edited` and the message says how.
    #[test]
    #[ignore = "finding 6 (2026-12-06): a whole PUT after a hand edit is refused"]
    fn a_whole_put_may_replace_a_hand_edit() {
        let s = server(true);
        let running = s.ask("GET", "/api/lineup", &[], "").etag.unwrap();
        std::fs::write(&s.file, LINEUP.replace("\"A\"", "\"HAND\"")).unwrap();
        let whole = LINEUP.replace("\"A\"", "\"WHOLE\"");
        let toml = [("Content-Type", "application/toml")];
        let g = s.ask("PUT", "/api/lineup", &toml, &whole);
        assert_eq!(
            code_of(&g),
            (409, Some("lineup_edited".into())),
            "{}",
            g.body
        );
        assert!(g.body.contains("If-Match"), "{}", g.body);
        let p = serde_json::json!({ "long_name": "x" });
        let g = s.json(
            "PATCH",
            "/api/lineup/carrier/1/program/a",
            &p,
            &[("If-Match", &running)],
        );
        assert_eq!(
            code_of(&g),
            (409, Some("lineup_edited".into())),
            "{}",
            g.body
        );
        let g = s.ask(
            "PUT",
            "/api/lineup",
            &[toml[0], ("If-Match", &running)],
            &whole,
        );
        assert_eq!(result_of(&g), (200, "applied".into(), true), "{}", g.body);
        assert_eq!(s.file(), whole);
    }

    /// Finding 7 (RFC 6570 simple expansion, which generated OpenAPI clients use for
    /// `{path}`): a key path sent as one segment with its slashes encoded (`%2F`) is the
    /// same path; an id with a slash in it is still one segment of a path whose slashes are
    /// not encoded.
    #[test]
    fn a_key_path_may_be_sent_encoded() {
        let s = server(true);
        let g = s.ask(
            "GET",
            "/api/lineup/carrier%2F1%2Fprogram%2Fa%2Fshort_name",
            &[],
            "",
        );
        assert_eq!((g.code, g.body.as_str()), (200, "\"A\"\n"), "{}", g.body);
        let g = s.json(
            "PATCH",
            "/api/lineup/carrier%2F1%2Fprogram%2Fa",
            &serde_json::json!({ "short_name": "ENC" }),
            &[],
        );
        assert_eq!(result_of(&g), (200, "applied".into(), true), "{}", g.body);
        // an id with a slash, in a path with plain slashes: one id
        let g = s.ask("GET", "/api/lineup/carrier/1/program/a%2Fb", &[], "");
        assert_eq!(g.code, 404);
        assert!(g.body.contains("/program/a%2Fb: "), "{}", g.body);
    }

    /// Finding 8: a reload, or a write, that changes nothing of the host is refused because
    /// the host's CPU count read at that moment is not the start's ("spare CPU cores: the
    /// decoder placement is set up at start"). The count a process sees changes under it
    /// (bagel's `lowprio.slice` has its `AllowedCPUs` set and cleared by systemd at run time:
    /// the refusals of the review at 11:38:26Z are the second its drop-in was written). The
    /// default of `spare_cpu_cores` is derived from the start's count, which no reload can
    /// change. Here the control API's thread, which makes the writes, runs on one CPU while
    /// the server was started on all of them. (On a machine of fewer than 12 CPUs the default
    /// is 2 cores either way, and this passes without the fix.)
    #[test]
    fn a_reload_does_not_read_the_host_s_cpus_again() {
        let s = server_with(Opts {
            host_env: true,
            api_cpus: Some(1),
            ..OPTS
        });
        let g = s.json(
            "PATCH",
            "/api/lineup/carrier/1/program/a",
            &serde_json::json!({ "short_name": "CPU" }),
            &[],
        );
        assert_eq!(result_of(&g), (200, "applied".into(), true), "{}", g.body);
        let r = s.ask("POST", "/api/reload", &[], "");
        assert_eq!(r.json()["result"], "unchanged", "{}", r.body);
    }
}
