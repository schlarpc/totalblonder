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
    /// The body's type was not given (or is curl's default for `-d`): read as JSON, and an
    /// error says so when it reads as something else.
    pub guessed: bool,
    /// The body is a JSON Patch (RFC 6902, `application/json-patch+json`), for a `PATCH` of
    /// the whole lineup.
    pub json_patch: bool,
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
    /// Where what a `POST` made is (`201 Created`).
    pub location: Option<String>,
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
        location: None,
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

/// The place of `key` among the keys of the table at `at` (a schema path, its lists'
/// elements `[]`: `carrier[].program[]`) by the loader's schema; a key the schema does not
/// have comes after every key it has.
fn rank(at: &str, key: &str) -> usize {
    let full = if at.is_empty() {
        key.to_owned()
    } else {
        format!("{at}.{key}")
    };
    crate::config::schema_order()
        .iter()
        .position(|k| *k == full)
        .unwrap_or(usize::MAX)
}

/// The schema path of `key` under `at`.
fn under(at: &str, key: &str) -> String {
    if at.is_empty() {
        key.to_owned()
    } else {
        format!("{at}.{key}")
    }
}

/// The members of `o` in the schema's order (those it does not have after, by name).
fn ranked<'a>(at: &str, o: &'a Map<String, Json>) -> Vec<(&'a String, &'a Json)> {
    let mut v: Vec<_> = o.iter().collect();
    v.sort_by_key(|(k, _)| rank(at, k));
    v
}

/// A JSON value as an inline TOML value at the schema path `at`. `null` is not a TOML value.
fn value_of(at: &str, j: &Json) -> Result<Value, String> {
    Ok(match j {
        Json::Null => {
            return Err("null is not a TOML value: leave the key out".into());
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
                arr.push(value_of(&format!("{at}[]"), x)?);
            }
            Value::Array(arr)
        }
        Json::Object(o) => Value::InlineTable(new_inline(at, o)?),
    })
}

fn new_inline(at: &str, o: &Map<String, Json>) -> Result<InlineTable, String> {
    let mut t = InlineTable::new();
    for (k, v) in ranked(at, o) {
        t.insert(k, value_of(&under(at, k), v)?);
    }
    Ok(t)
}

/// A JSON value as a new TOML item at the schema path `at`: an object is a table (inline
/// when `inline`, or when it holds values only and is not at the top: `video = { … }` among
/// a carrier's keys, as the example writes it), an array of objects an array of tables (so
/// the file reads as a person would write it), anything else a value; keys in the schema's
/// order. (A new table below the top has no place in the file, and was written after every
/// table that has one: `[carrier.video]` after the carrier's `[[carrier.program]]`, until
/// 2026-12-08.)
fn new_item(at: &str, j: &Json, inline: bool) -> Result<Item, String> {
    let leaf = |o: &Map<String, Json>| {
        o.values().all(|v| match v {
            Json::Object(_) => false,
            Json::Array(a) => !a.iter().any(Json::is_object),
            _ => true,
        })
    };
    Ok(match j {
        Json::Object(o) if !inline && !(at.contains('.') && leaf(o)) => {
            Item::Table(new_table(at, o)?)
        }
        Json::Array(a) if !inline && !a.is_empty() && a.iter().all(Json::is_object) => {
            let mut t = ArrayOfTables::new();
            for x in a {
                if let Json::Object(o) = x {
                    t.push(new_table(&format!("{at}[]"), o)?);
                }
            }
            Item::ArrayOfTables(t)
        }
        _ => Item::Value(value_of(at, j)?),
    })
}

fn new_table(at: &str, o: &Map<String, Json>) -> Result<Table, String> {
    let mut t = Table::new();
    for (k, v) in ranked(at, o) {
        t.insert(k, new_item(&under(at, k), v, false)?);
    }
    // (a table of tables only has no header of its own: `[input]` above `[[input.rtmp]]`)
    let implicit = t
        .iter()
        .all(|(_, i)| matches!(i, Item::Table(_) | Item::ArrayOfTables(_)));
    t.set_implicit(implicit);
    Ok(t)
}

// ------------------------------------------------------------------- the least change of a file

/// Makes the table `t` (at the schema path `at`) hold `want`, by the least change (SPEC
/// §13.5.5): a key that is as wanted is not touched, with its comments and layout; a value
/// that changes keeps its own decoration (its comment); a table, an inline table and an
/// array of tables are made so in place; a key no longer wanted goes; a new key goes where
/// the schema has it among its neighbors, indented as they are.
fn sync_table(t: &mut Table, at: &str, want: &Map<String, Json>) -> Result<(), String> {
    let gone: Vec<String> = t
        .iter()
        .map(|(k, _)| k.to_owned())
        .filter(|k| !want.contains_key(k))
        .collect();
    for k in gone {
        t.remove(&k);
    }
    for (k, w) in ranked(at, want) {
        let here = under(at, k);
        match t.get_mut(k) {
            Some(item) => {
                if json_of_item(item) != *w {
                    sync_item(item, &here, k, w)?;
                }
            }
            None => {
                let inline = t.iter().any(|(_, i)| {
                    matches!(i.as_value(), Some(Value::InlineTable(_)))
                        || i.as_array()
                            .is_some_and(|a| a.iter().any(|v| v.is_inline_table()))
                });
                let item = new_item(&here, w, inline)?;
                insert_ranked(t, at, k, item);
            }
        }
    }
    Ok(())
}

/// Inserts `item` as `key` into `t` after the last key that the schema has before it (or
/// first), indented as the value next to it.
fn insert_ranked(t: &mut Table, at: &str, key: &str, item: Item) {
    let r = rank(at, key);
    let keys: Vec<String> = t.iter().map(|(k, _)| k.to_owned()).collect();
    let at_ix = keys
        .iter()
        .rposition(|x| rank(at, x) <= r)
        .map_or(0, |i| i + 1);
    // the indentation of the nearest key-value line
    let indent = keys
        .iter()
        .enumerate()
        .filter(|(_, k)| t.get(k).is_some_and(Item::is_value))
        .min_by_key(|(i, _)| i.abs_diff(at_ix.saturating_sub(1)))
        .and_then(|(_, k)| t.key(k))
        .and_then(|k| k.leaf_decor().prefix().and_then(|p| p.as_str()))
        .map(|p| p.rsplit('\n').next().unwrap_or("").to_owned())
        .filter(|p| p.chars().all(|c| c == ' ' || c == '\t'))
        .unwrap_or_default();
    let mut new_key = toml_edit::Key::new(key);
    if item.is_value() && !indent.is_empty() {
        new_key.leaf_decor_mut().set_prefix(indent);
    }
    let mut rest = Vec::new();
    for k in &keys[at_ix..] {
        if let Some(e) = t.remove_entry(k) {
            rest.push(e);
        }
    }
    t.insert_formatted(&new_key, item);
    for (k, i) in rest {
        t.insert_formatted(&k, i);
    }
}

fn sync_item(item: &mut Item, at: &str, key: &str, w: &Json) -> Result<(), String> {
    match (item, w) {
        (Item::Table(t), Json::Object(o)) => sync_table(t, at, o),
        (Item::ArrayOfTables(a), Json::Array(ws))
            if !ws.is_empty() && ws.iter().all(Json::is_object) =>
        {
            sync_tables(a, at, key, ws)
        }
        (Item::Value(v), w) => sync_value(v, at, w),
        (item, w) => {
            *item = new_item(at, w, false)?;
            Ok(())
        }
    }
}

/// Makes the value `v` hold `w`, keeping its decoration; an inline table and an array are
/// made so element by element.
fn sync_value(v: &mut Value, at: &str, w: &Json) -> Result<(), String> {
    match (v, w) {
        (Value::InlineTable(t), Json::Object(o)) => sync_inline(t, at, o),
        (Value::Array(a), Json::Array(ws)) => {
            let el = format!("{at}[]");
            while a.len() > ws.len() {
                a.remove(a.len() - 1);
            }
            for (i, x) in ws.iter().enumerate() {
                match a.get_mut(i) {
                    Some(old) if json_of_value(old) == *x => {}
                    Some(old) => sync_value(old, &el, x)?,
                    None => a.push(value_of(&el, x)?),
                }
            }
            Ok(())
        }
        (v, w) => {
            let d = v.decor().clone();
            *v = value_of(at, w)?;
            *v.decor_mut() = d;
            Ok(())
        }
    }
}

fn sync_inline(t: &mut InlineTable, at: &str, want: &Map<String, Json>) -> Result<(), String> {
    let gone: Vec<String> = t
        .iter()
        .map(|(k, _)| k.to_owned())
        .filter(|k| !want.contains_key(k))
        .collect();
    for k in gone {
        t.remove(&k);
    }
    for (k, w) in ranked(at, want) {
        let here = under(at, k);
        match t.get_mut(k) {
            Some(v) if json_of_value(v) == *w => {}
            Some(v) => sync_value(v, &here, w)?,
            None => {
                // after the last key the schema has before it
                let r = rank(at, k);
                let keys: Vec<String> = t.iter().map(|(k, _)| k.to_owned()).collect();
                let ix = keys
                    .iter()
                    .rposition(|x| rank(at, x) <= r)
                    .map_or(0, |i| i + 1);
                let mut rest = Vec::new();
                for x in &keys[ix..] {
                    if let Some(e) = t.remove_entry(x) {
                        rest.push(e);
                    }
                }
                t.insert(k, value_of(&here, w)?);
                for (x, v) in rest {
                    t.insert_formatted(&x, v);
                }
            }
        }
    }
    Ok(())
}

/// Makes the array of tables `a` (the list `key` at `at`) hold the elements `ws`: an
/// element that is there (by its id, else by its place) is made so in place, a new one is
/// added. When the elements that stay change their order, they are laid out in the new one.
fn sync_tables(a: &mut ArrayOfTables, at: &str, key: &str, ws: &[Json]) -> Result<(), String> {
    let el = format!("{at}[]");
    let idk = id_key(key);
    let mut old: Vec<Option<Table>> = std::mem::take(a).into_iter().map(Some).collect();
    let id_of = |t: &Table, k: &str| t.get(k).and_then(Item::as_value).and_then(id_text);
    // each element wanted, by its id; one whose id is new takes the element at its place
    // whose id is no longer wanted (a rename keeps its layout); else by place
    let wanted: Vec<Option<String>> = ws
        .iter()
        .map(|w| idk.and_then(|k| w.get(k)).and_then(id_json))
        .collect();
    let by_id: Vec<Option<usize>> = wanted
        .iter()
        .map(|want| {
            let k = idk?;
            old.iter()
                .position(|t| want.is_some() && t.as_ref().and_then(|t| id_of(t, k)) == *want)
        })
        .collect();
    let mut out = ArrayOfTables::new();
    let (mut last, mut moved) = (None, false);
    for (i, w) in ws.iter().enumerate() {
        let Json::Object(o) = w else {
            continue;
        };
        let found = match idk {
            Some(k) => by_id[i].or_else(|| {
                old.get(i)
                    .and_then(Option::as_ref)
                    .filter(|t| !wanted.contains(&id_of(t, k)) && !by_id.contains(&Some(i)))
                    .map(|_| i)
            }),
            None => old.get(i).and_then(Option::as_ref).map(|_| i),
        };
        let t = match found.and_then(|n| old.get_mut(n).and_then(Option::take).map(|t| (n, t))) {
            Some((n, mut t)) => {
                moved |= last.is_some_and(|l| n < l);
                last = Some(n);
                sync_table(&mut t, &el, o)?;
                t
            }
            None => new_table(&el, o)?,
        };
        out.push(t);
    }
    if moved {
        for t in out.iter_mut() {
            unplace(t);
        }
    }
    *a = out;
    Ok(())
}

/// A table and the tables under it with no place in the file: laid out where the document
/// has them.
fn unplace(t: &mut Table) {
    t.set_position(None);
    for (_, i) in t.iter_mut() {
        match i {
            Item::Table(s) => unplace(s),
            Item::ArrayOfTables(a) => a.iter_mut().for_each(unplace),
            _ => {}
        }
    }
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

/// The text of a JSON value as a path segment names it (`1`, `news`).
fn id_json(j: &Json) -> Option<String> {
    match j {
        Json::String(s) => Some(s.clone()),
        Json::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// The element of the list `key` (its elements `a`) that `seg` names: its index.
fn element(key: &str, a: &[Json], seg: &str) -> Option<usize> {
    match id_key(key) {
        Some(k) => a
            .iter()
            .position(|e| e.get(k).and_then(id_json).as_deref() == Some(seg)),
        None => seg
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .filter(|n| *n < a.len()),
    }
}

/// Whether `j` is a list of tables (an empty list may become one).
fn is_list(j: &Json) -> bool {
    matches!(j, Json::Array(a) if a.iter().all(Json::is_object))
}

/// The JSON at `path` of the lineup `doc` (GET).
pub fn get(doc: &Json, path: &[&str]) -> Result<Json, Refusal> {
    let mut at = doc;
    let mut key = "";
    for seg in path {
        at = match at {
            Json::Object(o) => {
                key = seg;
                o.get(*seg).ok_or_else(|| not_found(path))?
            }
            Json::Array(a) if is_list(at) => element(key, a, seg)
                .and_then(|n| a.get(n))
                .ok_or_else(|| not_found(path))?,
            _ => return Err(not_found(path)),
        };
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

/// Applies the JSON merge patch (RFC 7396) `patch` to `target`.
fn merge_patch(target: &mut Json, patch: &Json) {
    let Json::Object(p) = patch else {
        target.clone_from(patch);
        return;
    };
    if !target.is_object() {
        *target = Json::Object(Map::new());
    }
    if let Json::Object(t) = target {
        for (k, v) in p {
            if v.is_null() {
                t.remove(k);
            } else {
                merge_patch(t.entry(k.clone()).or_insert(Json::Null), v);
            }
        }
    }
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
    let named = body.get(k).map(|v| id_json(v).unwrap_or_default());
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

/// Applies `op` at `path` of the lineup's JSON `at` (`full`: the whole path, for errors).
fn apply(at: &mut Json, path: &[&str], full: &[&str], op: &Op) -> Result<(), Refusal> {
    let (Some((k, rest)), Json::Object(t)) = (path.split_first(), at) else {
        return Err(not_found(full));
    };
    if rest.is_empty() {
        return apply_key(t, k, full, op);
    }
    if !t.contains_key(*k) {
        // (anything to delete must be there, and a list's element but one PUT by its id, for
        // which the list is made; a table on the way to a key that is written is made)
        if matches!(op, Op::Delete) {
            return Err(not_found(full));
        }
        if id_key(k).is_some() {
            if !(matches!(op, Op::Put(_)) && rest.len() == 1) {
                return Err(not_found(full));
            }
            t.insert((*k).to_owned(), Json::Array(Vec::new()));
        } else {
            t.insert((*k).to_owned(), Json::Object(Map::new()));
        }
    }
    let Some(item) = t.get_mut(*k) else {
        return Err(not_found(full));
    };
    match item {
        Json::Object(_) => apply(item, rest, full, op),
        Json::Array(a) if a.iter().all(Json::is_object) => {
            let (seg, rest2) = (rest[0], &rest[1..]);
            let n = element(k, a, seg);
            if rest2.is_empty() {
                return apply_element(k, a, n, seg, full, op);
            }
            match n.and_then(|n| a.get_mut(n)) {
                Some(e) => apply(e, rest2, full, op),
                None => Err(not_found(full)),
            }
        }
        _ => Err(refuse(
            "404 Not Found",
            "not_found",
            format!(
                "/api/lineup/{}: {k} is a value, not a table: address {k} itself",
                url_of(full)
            ),
        )),
    }
}

/// `op` on the key `k` of the table `t`.
fn apply_key(t: &mut Map<String, Json>, k: &str, full: &[&str], op: &Op) -> Result<(), Refusal> {
    match op {
        Op::Put(v) => {
            t.insert(k.to_owned(), v.clone());
        }
        Op::Patch(v) => {
            if !v.is_object() {
                return Err(bad("a merge patch: a JSON object".into()));
            }
            let sub = t.entry(k.to_owned()).or_insert(Json::Object(Map::new()));
            if !sub.is_object() {
                return Err(refuse(
                    "405 Method Not Allowed",
                    "not_a_table",
                    format!("{k} is not a table: PUT it"),
                ));
            }
            merge_patch(sub, v);
        }
        Op::Post(v) => {
            let body = object(v, "the element")?;
            let list = t.entry(k.to_owned()).or_insert(Json::Array(Vec::new()));
            let Json::Array(a) = list else {
                return Err(not_a_list(k));
            };
            if !a.iter().all(Json::is_object) {
                return Err(not_a_list(k));
            }
            if let Some(idk) = id_key(k) {
                let Some(id) = body.get(idk).and_then(id_json) else {
                    return Err(refuse(
                        "422 Unprocessable Entity",
                        "id_needed",
                        format!("a new element of {k} needs its {idk}"),
                    ));
                };
                if element(k, a, &id).is_some() {
                    return Err(refuse(
                        "409 Conflict",
                        "exists",
                        format!(
                            "{k} {id} exists: PUT /api/lineup/{}/{} replaces it",
                            url_of(full),
                            url_of(&[&id])
                        ),
                    ));
                }
            }
            a.push(Json::Object(body));
        }
        Op::Delete => {
            if t.remove(k).is_none() {
                return Err(not_found(full));
            }
        }
    }
    Ok(())
}

fn not_a_list(k: &str) -> Refusal {
    refuse(
        "405 Method Not Allowed",
        "not_a_list",
        format!("{k} is not a list of tables: PUT it"),
    )
}

/// `op` on the element `seg` (found at `at`) of the list `a`, whose key is `k`.
fn apply_element(
    k: &str,
    a: &mut Vec<Json>,
    at: Option<usize>,
    seg: &str,
    full: &[&str],
    op: &Op,
) -> Result<(), Refusal> {
    match (op, at) {
        (Op::Put(v), at) => {
            let body = Json::Object(with_id(k, object(v, "the element")?, seg)?);
            match at.and_then(|n| a.get_mut(n)) {
                Some(e) => *e = body,
                // (an element by id that is not there is added; one by place must be)
                None if id_key(k).is_some() => a.push(body),
                None => return Err(not_found(full)),
            }
        }
        (Op::Patch(v), Some(n)) => {
            let o = object(v, "a merge patch")?;
            if let Some(idk) = id_key(k)
                && o.contains_key(idk)
            {
                with_id(k, o, seg)?;
            }
            if let Some(e) = a.get_mut(n) {
                merge_patch(e, v);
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
                    url_of(&full[..full.len() - 1])
                ),
            ));
        }
        (_, None) => return Err(not_found(full)),
    }
    Ok(())
}

/// Where `at` (a byte offset) is in a request's body, in words.
fn body_place(text: &str, at: usize) -> String {
    let before = &text[..at.min(text.len())];
    let line = before.matches('\n').count() + 1;
    let col = before.len() - before.rfind('\n').map_or(0, |i| i + 1) + 1;
    format!("line {line}, column {col} of the request body")
}

/// The request's body as JSON; else 400 `bad_body`, placed in the body, with a hint when it
/// reads as something a person meant: TOML sent with no type, a word not quoted.
fn body_json(req: &Request) -> Result<Json, Refusal> {
    serde_json::from_slice(&req.body).map_err(|e| {
        let text = String::from_utf8_lossy(&req.body);
        let mut m = format!(
            "not JSON (line {}, column {} of the request body): {}",
            e.line(),
            e.column(),
            // (serde's own words, without its place, which is said above)
            e.to_string()
                .rsplit_once(" at line ")
                .map_or(e.to_string(), |(m, _)| m.to_owned())
        );
        let t = text.trim();
        if req.guessed
            && t.parse::<DocumentMut>()
                .is_ok_and(|d| !d.as_table().is_empty())
        {
            m.push_str(
                ". It reads as TOML: send it with Content-Type: application/toml to PUT \
                 /api/lineup",
            );
        } else if !t.is_empty()
            && !t.starts_with(['{', '[', '"'])
            && t.parse::<f64>().is_err()
            && !["true", "false", "null"].contains(&t)
        {
            m.push_str(&format!(
                ". A JSON string is quoted: send \"{}\" (curl -d '\"{}\"')",
                t.replace('"', "\\\""),
                t.replace('\'', "'\\''")
            ));
        }
        refuse("400 Bad Request", "bad_body", m)
    })
}

// -------------------------------------------------------------------- JSON Patch (RFC 6902)

/// A JSON Pointer (RFC 6901) of a JSON Patch as the API's key path: its segments unescaped
/// (`~1` is `/`, `~0` is `~`), resolved as the URL's are (an element by its id, else its place
/// from 1; `-` after a list is its end).
fn pointer(p: &str, at: &str) -> Result<Vec<String>, Refusal> {
    if p.is_empty() {
        return Ok(Vec::new());
    }
    let Some(rest) = p.strip_prefix('/') else {
        return Err(bad(format!(
            "{at}: {p:?} is not a JSON Pointer (it starts with /: \"/carrier/1/program/news\")"
        )));
    };
    Ok(rest
        .split('/')
        .map(|s| s.replace("~1", "/").replace("~0", "~"))
        .collect())
}

/// One operation of a JSON Patch, made on the lineup's JSON `doc`; `at` names it for errors.
fn patch_op(doc: &mut Json, op: &Json, at: &str) -> Result<(), Refusal> {
    let field = |k: &str| -> Result<&str, Refusal> {
        op.get(k)
            .and_then(Json::as_str)
            .ok_or_else(|| bad(format!("{at}: no {k:?} (a string)")))
    };
    let value = || -> Result<Json, Refusal> {
        op.get("value")
            .cloned()
            .ok_or_else(|| bad(format!("{at}: no \"value\"")))
    };
    let name = field("op")?;
    let path = pointer(field("path")?, at)?;
    let p: Vec<&str> = path.iter().map(String::as_str).collect();
    let in_op = |r: Refusal| Refusal {
        message: format!("{at}: {}", r.message),
        ..r
    };
    match name {
        "add" => add(doc, &p, value()?).map_err(in_op),
        "remove" => apply(doc, &p, &p, &Op::Delete).map_err(in_op),
        "replace" => {
            get(doc, &p).map_err(in_op)?;
            apply(doc, &p, &p, &Op::Put(value()?)).map_err(in_op)
        }
        "move" | "copy" => {
            let from = pointer(field("from")?, at)?;
            let f: Vec<&str> = from.iter().map(String::as_str).collect();
            let v = get(doc, &f).map_err(in_op)?;
            if name == "move" {
                apply(doc, &f, &f, &Op::Delete).map_err(in_op)?;
            }
            add(doc, &p, v).map_err(in_op)
        }
        "test" => {
            let v = value()?;
            let got = get(doc, &p).map_err(in_op)?;
            if got == v {
                Ok(())
            } else {
                Err(refuse(
                    "409 Conflict",
                    "test_failed",
                    format!("{at}: /{} is {got}, not {v}: nothing applied", url_of(&p)),
                ))
            }
        }
        o => Err(bad(format!(
            "{at}: op {o:?}: add, remove, replace, move, copy or test"
        ))),
    }
}

/// JSON Patch's `add` at the key path `p`: after a list, `-` appends; an element by its id
/// is added (409 `exists` when it is there); by its place, inserted there; any other key is
/// set.
fn add(doc: &mut Json, p: &[&str], v: Json) -> Result<(), Refusal> {
    let Some((last, up)) = p.split_last() else {
        return Err(bad(
            "add at the root: PUT /api/lineup replaces the whole lineup".into(),
        ));
    };
    let parent = get(doc, up).ok();
    let list_key = up.last().copied().unwrap_or("");
    if *last == "-" {
        return apply(doc, up, up, &Op::Post(v));
    }
    if parent.as_ref().is_some_and(|j| j.is_array() && is_list(j)) {
        let Some(Json::Array(a)) = parent else {
            return Err(not_found(p));
        };
        if id_key(list_key).is_some() {
            if element(list_key, &a, last).is_some() {
                return Err(refuse(
                    "409 Conflict",
                    "exists",
                    format!("/{} exists: replace it", url_of(p)),
                ));
            }
            return apply(doc, p, p, &Op::Put(v));
        }
        // (by place: inserted before the element there, or at the end)
        let n = last
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .filter(|n| *n <= a.len())
            .ok_or_else(|| not_found(p))?;
        let mut list = a;
        list.insert(n, v);
        return apply(doc, up, up, &Op::Put(Json::Array(list)));
    }
    apply(doc, p, p, &Op::Put(v))
}

/// A `null` left in a lineup (a PUT's body): not a TOML value.
fn no_nulls(j: &Json) -> Result<(), Refusal> {
    match j {
        Json::Null => Err(bad("null is not a TOML value: leave the key out".into())),
        Json::Array(a) => a.iter().try_for_each(no_nulls),
        Json::Object(o) => o.values().try_for_each(no_nulls),
        _ => Ok(()),
    }
}

/// The lineup text `text` with `req` made on it: a whole TOML body as it is; a JSON change
/// made on the lineup's JSON, and the file then made to hold the result by the least
/// change ([`sync_table`]), so that what the request does not change keeps its text. A
/// change that gives the lineup that runs gives `text` itself.
fn changed(text: &str, req: &Request) -> Result<String, Refusal> {
    let body = || body_json(req);
    let path: Vec<&str> = req.path.iter().map(String::as_str).collect();
    if path.is_empty() && req.method == Method::Put && req.toml {
        let t = String::from_utf8(req.body.clone()).map_err(|_| bad("not UTF-8".into()))?;
        // (a body that is not TOML is the request's fault: 400, placed in the body)
        if let Err(e) = t.parse::<DocumentMut>() {
            return Err(bad(format!(
                "not TOML ({}): {}",
                body_place(&t, e.span().map_or(0, |s| s.start)),
                e.message()
            )));
        }
        return Ok(t);
    }
    let mut doc = parse(text)?;
    let now = json_of_table(doc.as_table());
    let mut new = now.clone();
    match (path.is_empty(), req.method) {
        (true, Method::Put) => new = Json::Object(object(&body()?, "a whole lineup")?),
        (true, Method::Patch) if req.json_patch => {
            let Json::Array(ops) = body()? else {
                return Err(bad(
                    "a JSON Patch: a list of operations ([{\"op\": …, \"path\": …}])".into(),
                ));
            };
            for (i, op) in ops.iter().enumerate() {
                let at = format!(
                    "op {} ({})",
                    i + 1,
                    op.get("op").and_then(Json::as_str).unwrap_or("?")
                );
                patch_op(&mut new, op, &at)?;
            }
        }
        (true, Method::Patch) => {
            let p = body()?;
            object(&p, "a merge patch")?;
            merge_patch(&mut new, &p);
        }
        (true, m) => {
            return Err(refuse(
                "405 Method Not Allowed",
                "method",
                format!(
                    "{} /api/lineup: GET, PUT or PATCH the whole lineup",
                    m.name()
                ),
            ));
        }
        (false, m) => {
            let op = match m {
                Method::Get => return Ok(text.to_owned()),
                Method::Put => Op::Put(body()?),
                Method::Patch => Op::Patch(body()?),
                Method::Post => Op::Post(body()?),
                Method::Delete => Op::Delete,
            };
            apply(&mut new, &path, &path, &op)?;
        }
    }
    if new == now {
        return Ok(text.to_owned());
    }
    no_nulls(&new)?;
    let Json::Object(want) = &new else {
        return Err(bad("a whole lineup: a JSON object".into()));
    };
    sync_table(doc.as_table_mut(), "", want).map_err(bad)?;
    let out = doc.to_string();
    // (the least change must read as the lineup asked for; if it ever does not, the file is
    // written from the JSON, its layout lost, rather than wrong)
    if json_of(&out).ok().as_ref() != Some(&new) {
        tracing::warn!("lineup: the file's comments and layout are lost; it is written anew");
        return Ok(DocumentMut::from(new_table("", want).map_err(bad)?).to_string());
    }
    Ok(out)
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

/// The keys a program inherits from its carrier and from `[defaults]` (SPEC §13.5.2): the
/// list `audio` as a whole, the tables `video` and `captions` key by key, the others as
/// values.
const INHERITED: [&str; 6] = [
    "video",
    "audio",
    "standby_input",
    "captions",
    "passthrough",
    "importance",
];

/// The levels a key path is in force from, nearest first (each a name and the path of its
/// table), and the path under them; `None`: the key is not one a program inherits.
type Levels = (Vec<(&'static str, Vec<String>)>, Vec<String>);

fn levels(path: &[&str]) -> Option<Levels> {
    let own = |p: &[&str]| p.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    let (lv, rest): (Vec<(&'static str, Vec<String>)>, &[&str]) = match path {
        ["carrier", c, "program", p, rest @ ..] => (
            vec![
                ("program", own(&["carrier", c, "program", p])),
                ("carrier", own(&["carrier", c])),
                ("defaults", own(&["defaults"])),
            ],
            rest,
        ),
        ["carrier", c, rest @ ..] => (
            vec![
                ("carrier", own(&["carrier", c])),
                ("defaults", own(&["defaults"])),
            ],
            rest,
        ),
        ["defaults", rest @ ..] => (vec![("defaults", own(&["defaults"]))], rest),
        _ => return None,
    };
    (rest.first().is_some_and(|k| INHERITED.contains(k))).then(|| (lv, own(rest)))
}

/// `?resolved=1`: the value in force at `path` and where it is set (`from`: `program`,
/// `carrier`, `defaults`, or `default` when no level sets it and the loader's default
/// applies; a table resolved key by key has `from` per key).
fn resolve(doc: &Json, path: &[&str]) -> Result<Json, Refusal> {
    let Some((lv, rest)) = levels(path) else {
        let from = match path {
            ["carrier", _, "program", _, ..] => "program",
            ["carrier", ..] => "carrier",
            [top, ..] => top,
            [] => "lineup",
        };
        return Ok(serde_json::json!({ "value": get(doc, path)?, "from": from }));
    };
    let at = |prefix: &[String], tail: &[String]| -> Vec<String> {
        prefix.iter().chain(tail).cloned().collect()
    };
    let found = |p: &[String]| -> Option<Json> {
        let p: Vec<&str> = p.iter().map(String::as_str).collect();
        get(doc, &p).ok()
    };
    if rest.first().map(String::as_str) == Some("audio") {
        // (the list as a whole: the nearest level that has one)
        for (name, prefix) in &lv {
            if found(&at(prefix, &rest[..1])).is_some() {
                let p = at(prefix, &rest);
                let v = found(&p)
                    .ok_or_else(|| not_found(&p.iter().map(String::as_str).collect::<Vec<_>>()))?;
                return Ok(serde_json::json!({ "value": v, "from": name }));
            }
        }
        return Ok(serde_json::json!({ "value": null, "from": "default" }));
    }
    // key by key, the farthest level first, each nearer one over it
    let mut value = Json::Null;
    let mut from = Json::Null;
    for (name, prefix) in lv.iter().rev() {
        if let Some(v) = found(&at(prefix, &rest)) {
            overlay(&mut value, &mut from, &v, name);
        }
    }
    if value.is_null() {
        from = "default".into();
    }
    Ok(serde_json::json!({ "value": value, "from": from }))
}

/// `v` (set at the level `name`) over `value`, `from` saying for each key where it is set.
fn overlay(value: &mut Json, from: &mut Json, v: &Json, name: &str) {
    match (value.is_object(), v) {
        (true, Json::Object(o)) => {
            if !from.is_object() {
                *from = Json::Object(Map::new());
            }
            for (k, x) in o {
                let (Json::Object(vt), Json::Object(ft)) = (&mut *value, &mut *from) else {
                    return;
                };
                let slot = vt.entry(k.clone()).or_insert(Json::Null);
                let fslot = ft.entry(k.clone()).or_insert(Json::Null);
                overlay(slot, fslot, x, name);
            }
        }
        (_, Json::Object(o)) => {
            *value = Json::Object(Map::new());
            *from = Json::Object(Map::new());
            for (k, x) in o {
                if let (Json::Object(vt), Json::Object(ft)) = (&mut *value, &mut *from) {
                    vt.insert(k.clone(), x.clone());
                    ft.insert(k.clone(), leaf_from(x, name));
                }
            }
        }
        (_, x) => {
            *value = x.clone();
            *from = name.into();
        }
    }
}

/// Where each key of `x`, set at `name`, is set.
fn leaf_from(x: &Json, name: &str) -> Json {
    match x {
        Json::Object(o) => Json::Object(
            o.iter()
                .map(|(k, v)| (k.clone(), leaf_from(v, name)))
                .collect(),
        ),
        _ => name.into(),
    }
}

/// `GET` under `/api/lineup` of the lineup that runs (`toml`: the whole file as TOML;
/// `resolved`: the value in force and where it is set, [`resolve`]).
pub fn read(now: &LineupNow, path: &[String], toml: bool, resolved: bool) -> Answer {
    let etag = Some(source::etag(&now.text));
    if toml && path.is_empty() {
        return Answer {
            status: "200 OK",
            content_type: "application/toml",
            body: now.text.clone(),
            etag,
            location: None,
        };
    }
    let doc = match json_of(&now.text) {
        Ok(d) => d,
        Err(e) => return error("500 Internal Server Error", "lineup_unreadable", e),
    };
    let p: Vec<&str> = path.iter().map(String::as_str).collect();
    let got = if resolved {
        resolve(&doc, &p)
    } else {
        get(&doc, &p).map_err(|r| match levels(&p) {
            // (a key a program inherits, not set at this level)
            Some((lv, rest)) if lv.len() > 1 => Refusal {
                message: format!(
                    "/api/lineup/{}: not set here; {} is inherited from {}: GET it with \
                     ?resolved=1",
                    url_of(&p),
                    rest[0],
                    lv[1..]
                        .iter()
                        .map(|(n, _)| if *n == "defaults" { "[defaults]" } else { *n })
                        .collect::<Vec<_>>()
                        .join(" or ")
                ),
                ..r
            },
            _ => r,
        })
    };
    match got {
        Ok(j) => Answer {
            status: "200 OK",
            content_type: "application/json",
            body: format!("{j}\n"),
            etag,
            location: None,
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
            "the lineup is read-only: the host file names no lineup file ([lineup] file)",
        );
    };
    let etag = source::etag(&running.text);
    // 1. the file on disk must be the lineup that runs; or the request is a whole PUT that
    // names the lineup that runs by its ETag, and replaces the edit (or the missing file)
    // with the lineup it sends
    let disk = match on_disk(&file) {
        Ok(d) => d,
        Err(e) => return e,
    };
    let names_running = req
        .if_match
        .as_deref()
        .is_some_and(|m| crate::control::tag_matches(m, &etag));
    if disk.as_deref() != Some(running.text.as_str())
        && !(req.path.is_empty() && req.method == Method::Put && names_running)
    {
        return edited(&file, disk.is_some(), &etag);
    }
    // 2. the precondition
    if let Some(m) = &req.if_match
        && m.trim() != "*"
        && !crate::control::tag_matches(m, &etag)
    {
        let mut e = error(
            "412 Precondition Failed",
            "precondition_failed",
            "the lineup changed since it was read: read it again and make the change on it"
                .to_owned(),
        );
        e.etag = Some(etag);
        return e;
    }
    // 3. the new lineup
    let new_text = match changed(&running.text, req) {
        Ok(t) => t,
        Err(r) => return error(r.status, r.code, r.message),
    };
    // (what takes something off the air, or removes by place, must name what it replaces)
    if !req.dry
        && req.if_match.is_none()
        && let Some(why) = needs_if_match(&running.text, &new_text, req)
    {
        let mut e = error(
            "428 Precondition Required",
            "precondition_required",
            format!("{why}: send If-Match: {etag}, or ?dry_run=1"),
        );
        e.etag = Some(etag);
        return e;
    }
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
                seed_state: None,
            }),
            notes: Vec::new(),
        })
        .map_err(|e| e.to_string());
    let report = if req.dry {
        reloader.dry_run_read(read, &label, now)
    } else {
        reloader.write_read(read, &label, now)
    };
    // (a lineup that is the one that runs is not written: the file keeps its bytes, the
    // ETag stays)
    let accepted = !req.dry
        && disk.as_deref() != Some(new_text.as_str())
        && matches!(
            report.result,
            Outcome::Applied | Outcome::Unchanged | Outcome::Started
        );
    // 5. the file, when the reload is accepted
    let mut status = status_of(report.result);
    let mut written = false;
    let mut problem = None;
    if accepted {
        if on_disk(&file).ok() != Some(disk.clone()) {
            problem = Some(("lineup_edited", edited(&file, true, &etag)));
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
        "etag": source::etag(after).trim_matches('"'),
        "written": written,
    });
    if let Some((_, e)) = problem
        && let Ok(j) = serde_json::from_str::<Json>(&e.body)
    {
        doc["error"] = j["error"].clone();
    }
    // (a program put under a carrier while another has it: a move is one JSON Patch)
    if let Some(h) = move_hint(req, &running.text, report.error.as_deref())
        && let Some(n) = doc["report"]["notes"].as_array_mut()
    {
        n.push(Json::String(h));
    }
    // (a POST that made an element: 201, and where it is; a reload that started: where it
    // is followed)
    let mut location = None;
    if status == "202 Accepted" {
        location = report.id.map(|id| format!("/api/reloads/{id}"));
    }
    if req.method == Method::Post && written && status == "200 OK" {
        status = "201 Created";
        location = created(req, &new_text);
    }
    Answer {
        status,
        content_type: "application/json",
        body: format!("{doc}\n"),
        etag: Some(source::etag(after)),
        location,
    }
}

/// When a write puts a program under a carrier while another carrier has a program of its
/// id (the loader: "this program id is used twice"), how to move it instead: one JSON Patch.
fn move_hint(req: &Request, running: &str, error: Option<&str>) -> Option<String> {
    if !error?.contains("this program id is used twice") {
        return None;
    }
    let (to, id) = match req.path.as_slice() {
        [c, to, p, id] if c == "carrier" && p == "program" => (to, id),
        [c, to, p] if c == "carrier" && p == "program" => (
            to,
            &serde_json::from_slice::<Json>(&req.body)
                .ok()?
                .get("id")
                .and_then(id_json)?,
        ),
        _ => return None,
    };
    let doc = json_of(running).ok()?;
    let from = doc["carrier"].as_array()?.iter().find_map(|c| {
        c["program"]
            .as_array()?
            .iter()
            .any(|p| p.get("id").and_then(id_json).as_deref() == Some(id.as_str()))
            .then(|| c.get("id").and_then(id_json))?
    })?;
    if from == *to {
        return None;
    }
    let at = |c: &str| Json::String(format!("/carrier/{c}/program/{}", url_of(&[id])));
    Some(format!(
        "program {id} is on carrier {from}: to move it, PATCH /api/lineup with \
         Content-Type: application/json-patch+json and [{{\"op\": \"move\", \"from\": {}, \
         \"path\": {}}}]",
        at(&from),
        at(to)
    ))
}

/// Where the element a `POST` appended is, in the lineup `text`: its id, else its place.
fn created(req: &Request, text: &str) -> Option<String> {
    let path: Vec<&str> = req.path.iter().map(String::as_str).collect();
    let key = path.last()?;
    let seg = match id_key(key) {
        Some(k) => serde_json::from_slice::<Json>(&req.body)
            .ok()?
            .get(k)
            .and_then(id_json)?,
        None => get(&json_of(text).ok()?, &path)
            .ok()?
            .as_array()?
            .len()
            .to_string(),
    };
    Some(format!("/api/lineup/{}/{}", url_of(&path), url_of(&[&seg])))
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
                        "the host file {} differs from what runs",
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
                        "the lineup file {} was edited and differs from what runs",
                        f.display()
                    ));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    off = true;
                    why.push(format!("the lineup file {} is missing", f.display()));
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

/// Why the write `req`, from the lineup `old` to `new`, must carry `If-Match` (finding 13
/// and 16 of the review of 2026-12-06), if it must: it takes carriers or programs off the
/// air (by any verb), it removes a whole list, or it removes an element by its place, which
/// names another element once the list has changed.
fn needs_if_match(old: &str, new: &str, req: &Request) -> Option<String> {
    let (Ok(a), Ok(b)) = (json_of(old), json_of(new)) else {
        return None;
    };
    let ids = |j: &Json, k: &str| -> Vec<String> {
        j.as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| e.get(k).and_then(id_json))
            .collect()
    };
    let programs = |j: &Json| -> Vec<(String, String)> {
        j["carrier"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|c| {
                let cid = c.get("id").and_then(id_json).unwrap_or_default();
                ids(&c["program"], "id")
                    .into_iter()
                    .map(move |p| (cid.clone(), p))
            })
            .collect()
    };
    let mut off = Vec::new();
    let kept_carriers = ids(&b["carrier"], "id");
    let (pa, pb) = (programs(&a), programs(&b));
    for c in ids(&a["carrier"], "id") {
        if !kept_carriers.contains(&c) {
            let on: Vec<&str> = pa
                .iter()
                .filter(|(x, _)| *x == c)
                .map(|(_, p)| p.as_str())
                .collect();
            off.push(if on.is_empty() {
                format!("carrier {c}")
            } else {
                format!("carrier {c} (its programs {})", on.join(", "))
            });
        }
    }
    for (c, p) in &pa {
        if kept_carriers.contains(c) && !pb.iter().any(|(_, q)| q == p) {
            off.push(format!("program {p} (carrier {c})"));
        }
    }
    if !off.is_empty() {
        return Some(format!("this takes off the air: {}", off.join("; ")));
    }
    if req.method == Method::Delete && !req.path.is_empty() {
        let path: Vec<&str> = req.path.iter().map(String::as_str).collect();
        if get(&a, &path).is_ok_and(|j| j.is_array() && is_list(&j)) {
            return Some(format!(
                "this removes the whole list /api/lineup/{}",
                url_of(&path)
            ));
        }
        if let [.., key, _] = path.as_slice()
            && id_key(key).is_none()
            && get(&a, &path[..path.len() - 1]).is_ok_and(|j| is_list(&j))
        {
            return Some(format!(
                "this removes /api/lineup/{} by its place",
                url_of(&path)
            ));
        }
    }
    None
}

/// The lineup file on disk: its text, or `None` when it is missing. `Err`: it cannot be read
/// (409 `lineup_edited`).
fn on_disk(file: &Path) -> Result<Option<String>, Answer> {
    match std::fs::read_to_string(file) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(error(
            "409 Conflict",
            "lineup_edited",
            format!("{}: {e}", file.display()),
        )),
    }
}

/// 409 `lineup_edited`: the lineup file on disk is not the lineup that runs (`there`: it
/// exists, else it is missing); `etag` is the running lineup's.
fn edited(file: &Path, there: bool, etag: &str) -> Answer {
    let what = if there {
        "was edited and differs from what runs"
    } else {
        "is missing"
    };
    error(
        "409 Conflict",
        "lineup_edited",
        format!(
            "{} {what}: PUT a whole lineup with If-Match: {etag} to replace it",
            file.display()
        ),
    )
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
         [[input.rtmp]]\nid = \"studio\"\n";

    /// A server's control API with a real reload transaction (no threads to apply to: the
    /// tables' changes apply, carriers and programs added are refused), on a host file with
    /// a lineup file.
    struct Server {
        addr: SocketAddr,
        /// The API's token, made in the test's own directory as the server makes it.
        token: String,
        dir: tempfile::TempDir,
        host: PathBuf,
        file: PathBuf,
        seed: PathBuf,
        /// (one test server at a time: the reload's host checks bind the lineup's input
        /// port, 127.0.0.1:1935, which two of them would take from each other; nextest runs
        /// each test in a process of its own, so the lock is a file's, not a mutex's)
        _one: std::fs::File,
    }

    /// The lock every test server of every test process takes (`flock` on a file in the
    /// temporary directory).
    fn one() -> std::fs::File {
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(std::env::temp_dir().join("totalblonder-lineup-tests.lock"))
            .unwrap();
        f.lock().unwrap();
        f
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
        /// The CPUs the thread that makes the writes and reloads may run on (`None`: as the
        /// test's).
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
        let one = one();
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
        // (as a start: the keys the server keeps for RTMP and SRT inputs, made)
        let made = crate::secrets::fill(&read.text, crate::secrets::Make::Keep).unwrap();
        let plant = if o.host_env {
            let h = crate::config::Host {
                made_secrets: made,
                ..crate::config::Host::from_env()
            };
            crate::config::load_with(&read.text, &h).unwrap()
        } else {
            let h = crate::config::Host {
                made_secrets: made,
                ..crate::config::Host::default()
            };
            crate::config::load_with(&read.text, &h).unwrap()
        };
        // (the hub's and the audio thread's mailboxes, read by nobody: what they would apply
        // is not this test's)
        let (hub, hub_rx) = std::sync::mpsc::sync_channel(64);
        let (audio, audio_rx) = std::sync::mpsc::channel();
        let (car, car_rx) = std::sync::mpsc::sync_channel(64);
        std::mem::forget((hub_rx, audio_rx, car_rx));
        let c = &plant.carriers[0];
        let status = crate::reload::SharedStatus::default();
        let stats = crate::reload::ReloadStats::default();
        let mut r = Reloader::new(
            read.text,
            plant.clone(),
            crate::reload::Targets {
                ttl: None,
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
            stats.clone(),
            status.clone(),
            1_800_000_000,
        );
        if !o.host_env {
            r.host = Some(crate::config::Host::default());
        }
        let mut reg = Registry::default();
        let token_file = dir.path().join("api-token");
        let token = crate::token::load_or_make(&token_file).unwrap();
        reg.set_auth(crate::control::Auth {
            token,
            file: token_file.clone(),
        });
        let token = std::fs::read_to_string(&token_file)
            .unwrap()
            .trim_end()
            .to_owned();
        stats.register(&mut reg);
        reg.set_lineup(r.lineup());
        reg.set_status(status.clone());
        {
            let p = plant.clone();
            reg.set_config(Arc::new(move || crate::config::explain::json(&p)));
        }
        // (`/healthz` as the server has it)
        reg.add_health(health(r.lineup(), status.clone(), Some(host.clone())));
        let r = Arc::new(Mutex::new(r));
        let (r1, r2, path) = (r.clone(), r, host.clone());
        // (the thread that makes the writes and the reloads runs on the first `api_cpus`
        // CPUs, when given, while the server was started on all of them)
        let cpus = o.api_cpus;
        reg.set_lineup_write(Arc::new(move |req| {
            Ok(on_cpus(cpus, || {
                write(&mut r1.lock().unwrap(), &req, 1_800_000_000)
            }))
        }));
        reg.set_reload(Arc::new(move |dry| {
            Ok(on_cpus(cpus, || {
                let mut r = r2.lock().unwrap();
                if dry {
                    r.dry_run(&path, 1_800_000_000)
                } else {
                    r.reload(&path, 1_800_000_000)
                }
            }))
        }));
        let reg = Arc::new(reg);
        let serving = crate::control::serve("127.0.0.1:0".parse().unwrap(), reg).unwrap();
        let addr = serving.addr();
        std::mem::forget(serving);
        Server {
            addr,
            token,
            dir,
            host,
            file,
            seed,
            _one: one,
        }
    }

    /// `f`, on a thread of its own kept to the first `cpus` CPUs (`None`: here).
    fn on_cpus<T: Send>(cpus: Option<usize>, f: impl FnOnce() -> T + Send) -> T {
        let Some(n) = cpus else {
            return f();
        };
        std::thread::scope(|sc| {
            sc.spawn(|| {
                let all =
                    u32::try_from(std::thread::available_parallelism().unwrap().get()).unwrap();
                let off: Vec<u32> = (u32::try_from(n).unwrap()..all).collect();
                tb_sandbox::sched::keep_off(&off).unwrap();
                f()
            })
            .join()
            .unwrap()
        })
    }

    /// One answer: the status code, the headers, the body.
    struct Got {
        code: u16,
        status: String,
        ctype: String,
        etag: Option<String>,
        headers: Vec<(String, String)>,
        body: String,
    }

    impl Got {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }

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
                "{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Length: {}\r\nAuthorization: Bearer {}\r\n",
                body.len(),
                self.token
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
                head.lines().find_map(|l| {
                    let (k, v) = l.split_once(": ")?;
                    k.eq_ignore_ascii_case(n).then(|| v.to_owned())
                })
            };
            let path = target.split('?').next().unwrap();
            let template =
                crate::control::route_of(if method == "HEAD" { "GET" } else { method }, path)
                    .unwrap_or(path);
            let got = Got {
                code: status[..3].parse().unwrap(),
                ctype: header("Content-Type").unwrap_or_default(),
                etag: header("ETag"),
                headers: head
                    .lines()
                    .skip(1)
                    .filter_map(|l| l.split_once(": "))
                    .map(|(n, v)| (n.to_owned(), v.to_owned()))
                    .collect(),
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
        let t = s.ask("GET", "/api/lineup.toml", &[], "");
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
        for p in ["/api/lineup", "/api/lineup.toml", "/api/lineup/input"] {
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
        assert_eq!(j["etag"].as_str(), Some(source::etag(&f).trim_matches('"')));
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
        let t = DocumentMut::from(new_table("", j.as_object().unwrap()).unwrap()).to_string();
        assert_eq!(json_of(&t).unwrap(), j);
        assert!(t.contains("[[c]]") && t.contains("[e]"), "{t}");
        assert!(value_of("", &Json::Null).is_err());
        let s = server(true);
        let g = s.json(
            "PATCH",
            "/api/lineup/carrier/1/program/a/video",
            &serde_json::json!({ "weight": 2 }),
            &[],
        );
        assert_eq!(g.code, 200, "{}", g.body);
    }

    /// Every value of `j` with its path.
    fn leaves(j: &Json, at: Vec<String>, out: &mut Vec<(Vec<String>, Json)>) {
        match j {
            Json::Object(o) => {
                for (k, v) in o {
                    let mut p = at.clone();
                    p.push(k.clone());
                    leaves(v, p, out);
                }
            }
            Json::Array(a) if !a.is_empty() && a.iter().all(Json::is_object) => {
                for (i, v) in a.iter().enumerate() {
                    let mut p = at.clone();
                    p.push(i.to_string());
                    leaves(v, p, out);
                }
            }
            v => out.push((at, v.clone())),
        }
    }

    fn at_mut<'a>(j: &'a mut Json, p: &[String]) -> &'a mut Json {
        p.iter().fold(j, |j, s| match j {
            Json::Array(a) => &mut a[s.parse::<usize>().unwrap()],
            j => &mut j[s.as_str()],
        })
    }

    /// The keys the server makes (SPEC §13.5.1, `crate::secrets`), through the API: an SRT
    /// input with no key in the host file has one of the server's, said with where to send;
    /// an RTMP input's key from the host file is not said and cannot be renewed here; a new
    /// key is taken by the reload that follows, and one whose reload is not accepted leaves
    /// the old one in the store, in force.
    #[test]
    fn the_api_says_an_input_s_key_and_makes_a_new_one() {
        let lineup: &'static str =
            Box::leak(format!("{LINEUP}[[input.srt]]\nid = \"cam\"\n").into_boxed_str());
        let s = server_with(Opts { lineup, ..OPTS });
        let store = s.dir.path().join(crate::secrets::FILE_NAME);
        let kept = crate::secrets::read(&store).unwrap();
        assert_eq!(kept.keys().collect::<Vec<_>>(), ["cam"]);
        let p = s.ask("GET", "/api/inputs/cam/publish", &[], "");
        assert_eq!(p.code, 200, "{}", p.body);
        let j = p.json();
        assert_eq!(
            (
                j["kind"].as_str(),
                j["port"].as_u64(),
                j["stream_id"].as_str()
            ),
            (Some("srt"), Some(9000), Some("cam"))
        );
        assert_eq!(
            (j["key"].as_str(), j["key_from"].as_str()),
            (Some(kept["cam"].as_str()), Some("server"))
        );
        let p = s.ask("GET", "/api/inputs/studio/publish", &[], "");
        let j = p.json();
        assert_eq!(
            (j["app"].as_str(), j["key"].clone(), j["key_from"].as_str()),
            (Some("live"), Json::Null, Some("host"))
        );
        assert!(!p.body.contains("sekrit"), "{}", p.body);
        assert_eq!(
            code_of(&s.ask("GET", "/api/inputs/nope/publish", &[], "")),
            (404, Some("not_found".into()))
        );
        let g = s.ask("POST", "/api/inputs/studio/key", &[], "");
        assert_eq!(code_of(&g), (409, Some("host_key".into())), "{}", g.body);
        // a new key: made, and taken by the reload that follows (the input made anew)
        let g = s.ask("POST", "/api/inputs/cam/key", &[], "");
        assert_eq!(g.code, 200, "{}", g.body);
        assert_eq!(g.json()["result"], "applied", "{}", g.body);
        let renewed = crate::secrets::read(&store).unwrap();
        assert_ne!(renewed["cam"], kept["cam"]);
        assert_eq!(renewed["cam"].len(), 32);
        // one whose reload is not accepted (the lineup file broken by hand) is undone
        let text = std::fs::read_to_string(&s.file).unwrap();
        std::fs::write(&s.file, format!("{text}[[input.srt]]\nid = \"cam\"\n")).unwrap();
        let g = s.ask("POST", "/api/inputs/cam/key", &[], "");
        assert_eq!(g.code, 422, "{}", g.body);
        assert_eq!(
            crate::secrets::read(&store).unwrap(),
            renewed,
            "a new key whose reload was not accepted is undone"
        );
        std::fs::write(&s.file, text).unwrap();
    }

    /// A new input's key exists before Apply (owner, 2026-12-08: "Made when applied" was no
    /// use to someone setting up the sender): the check (a dry run) makes it and keeps it
    /// pending, out of the lineup and the patch; the publish route says it with where to
    /// send; the apply takes the same key into the store; a later check without the input
    /// drops a pending key.
    #[test]
    fn a_new_input_s_key_is_made_at_its_check_and_kept_by_its_apply() {
        let s = server_with(OPTS);
        let store = s.dir.path().join(crate::secrets::FILE_NAME);
        let pending = crate::secrets::pending_path(&store);
        let add =
            |id: &str| format!(r#"[{{"op":"add","path":"/input/srt","value":[{{"id":"{id}"}}]}}]"#);
        let patch = [("Content-Type", "application/json-patch+json")];
        // the check: a key made, pending, and said; nothing in the lineup or the store
        let g = s.ask("PATCH", "/api/lineup?dry_run=1", &patch, &add("cam"));
        assert_eq!(g.code, 200, "{}", g.body);
        assert_eq!(g.json()["report"]["result"], "planned", "{}", g.body);
        let made = crate::secrets::read_pending(&store).unwrap();
        let key = made["cam"].key.clone();
        assert_eq!((made["cam"].kind.as_str(), key.len()), ("srt", 32));
        assert!(!crate::secrets::read(&store).unwrap().contains_key("cam"));
        assert!(
            !s.file().contains(&key) && !g.body.contains(&key),
            "{}",
            g.body
        );
        let p = s.ask("GET", "/api/inputs/cam/publish", &[], "");
        assert_eq!(p.code, 200, "{}", p.body);
        let j = p.json();
        assert_eq!(
            (
                j["kind"].as_str(),
                j["key"].as_str(),
                j["key_from"].as_str(),
                j["stream_id"].as_str()
            ),
            (Some("srt"), Some(key.as_str()), Some("server"), Some("cam"))
        );
        // a second check keeps the same key
        s.ask("PATCH", "/api/lineup?dry_run=1", &patch, &add("cam"));
        assert_eq!(
            crate::secrets::read_pending(&store).unwrap()["cam"].key,
            key
        );
        // the apply takes it unchanged; nothing is pending after it
        let g = s.ask("PATCH", "/api/lineup", &patch, &add("cam"));
        assert_eq!(g.code, 200, "{}", g.body);
        assert_eq!(g.json()["report"]["result"], "applied", "{}", g.body);
        assert_eq!(crate::secrets::read(&store).unwrap()["cam"], key);
        assert!(!pending.exists());
        // (the publish route of a running input reads the store: the test above)
        // a check of another new input, then one without it: its pending key is dropped
        let other = r#"[{"op":"add","path":"/input/srt/-","value":{"id":"van"}}]"#;
        let g = s.ask("PATCH", "/api/lineup?dry_run=1", &patch, other);
        assert_eq!(g.code, 200, "{}", g.body);
        assert!(
            crate::secrets::read_pending(&store)
                .unwrap()
                .contains_key("van")
        );
        let g = s.json(
            "PATCH",
            "/api/lineup/carrier/1/program/a?dry_run=1",
            &serde_json::json!({ "short_name": "NEWS" }),
            &[],
        );
        assert_eq!(g.code, 200, "{}", g.body);
        assert!(!pending.exists());
        assert_eq!(
            code_of(&s.ask("GET", "/api/inputs/van/publish", &[], "")),
            (404, Some("not_found".into()))
        );
    }

    /// A new element's tables as a person writes them (SPEC §13.5.5): a carrier added with
    /// its `video`, and a program moved onto it, in one JSON Patch (the web UI's Carriers
    /// page). The new `video` is an inline table among the carrier's keys, as the example
    /// writes it; until 2026-12-08 it was a `[carrier.video]` table after the moved
    /// program's `[[carrier.program]]` (the same lineup, out of the file's order).
    #[test]
    fn a_new_element_s_table_is_written_among_its_keys() {
        let text = "[[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n\n\
                    \x20 [[carrier.program]]\n  number = 1\n  id = \"a\"\n  short_name = \"A\"\n\
                    \x20 virtual_channel = \"20.1\"\n  source_id = 1\n";
        let ops = serde_json::json!([
            { "op": "add", "path": "/carrier/2", "value": {
                "id": 2, "destination": "udp://239.1.1.2:5000",
                "video": { "format": "720p", "max_kbps": 9000 } } },
            { "op": "move", "from": "/carrier/1/program/a", "path": "/carrier/2/program/a" },
            { "op": "remove", "path": "/carrier/1" },
        ]);
        let out = changed(
            text,
            &Request {
                method: Method::Patch,
                path: Vec::new(),
                body: ops.to_string().into_bytes(),
                toml: false,
                guessed: false,
                json_patch: true,
                if_match: None,
                dry: false,
            },
        )
        .unwrap();
        assert!(!out.contains("[carrier.video]"), "{out}");
        let video = out.find("video = { format = \"720p\", max_kbps = 9000 }");
        let program = out.find("[[carrier.program]]");
        assert!(video.is_some() && video < program, "{out}");
    }

    /// The least change of a file (SPEC §13.5.5), on the example's whole lineup: each value
    /// changed alone, by a whole JSON PUT, reads back as asked and changes one line of the
    /// file; a value removed and one added read back as asked; the programs of a carrier in
    /// another order read back in it; the lineup PUT as it is gives the file itself.
    #[test]
    fn the_least_change_of_the_example_reads_as_asked() {
        let text = source::lineup_of(crate::config::tests::EXAMPLE);
        let now = json_of(&text).unwrap();
        let put = |j: &Json| {
            changed(
                &text,
                &Request {
                    method: Method::Put,
                    path: Vec::new(),
                    body: j.to_string().into_bytes(),
                    toml: false,
                    guessed: false,
                    json_patch: false,
                    if_match: None,
                    dry: false,
                },
            )
            .unwrap()
        };
        assert_eq!(put(&now), text);
        let mut all = Vec::new();
        leaves(&now, Vec::new(), &mut all);
        assert!(all.len() > 40, "{}", all.len());
        for (p, v) in &all {
            let mut want = now.clone();
            *at_mut(&mut want, p) = match v {
                Json::String(s) => format!("{s}x").into(),
                Json::Bool(b) => (!b).into(),
                Json::Number(n) if n.is_f64() => (n.as_f64().unwrap() + 0.5).into(),
                Json::Number(n) => (n.as_i64().unwrap() + 100).into(),
                Json::Array(a) if a.is_empty() => serde_json::json!([1]),
                Json::Array(_) => serde_json::json!([]),
                _ => continue,
            };
            let out = put(&want);
            assert_eq!(json_of(&out).unwrap(), want, "{p:?}");
            let differ = text
                .lines()
                .zip(out.lines())
                .filter(|(a, b)| a != b)
                .count();
            assert!(
                differ == 1 && text.lines().count() == out.lines().count(),
                "{p:?}: {differ} lines\n{out}"
            );
            // removed
            let mut gone = now.clone();
            let (last, up) = p.split_last().unwrap();
            if let Json::Object(o) = at_mut(&mut gone, up) {
                o.remove(last);
            }
            assert_eq!(json_of(&put(&gone)).unwrap(), gone, "{p:?} removed");
        }
        // a key added
        let mut more = now.clone();
        more["carrier"][0]["program"][0]["long_name"] = "Added".into();
        assert_eq!(json_of(&put(&more)).unwrap(), more);
        // the programs of the first carrier the other way round
        let mut turned = now.clone();
        if let Json::Array(a) = &mut turned["carrier"][0]["program"] {
            a.reverse();
        }
        assert_eq!(json_of(&put(&turned)).unwrap(), turned);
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

    /// Finding 13 of the review of 2026-12-06: a write that takes a carrier or a program off
    /// the air, by any verb (a DELETE of it, of a whole list, a PUT or a root PATCH that
    /// leaves it out), must name what it replaces by `If-Match`, else 428 saying what would go
    /// off the air; a dry run, and a write that takes nothing off, need none.
    #[test]
    fn taking_something_off_the_air_needs_if_match() {
        let s = server(true);
        let etag = s.ask("GET", "/api/lineup", &[], "").etag.unwrap();
        for (m, target) in [
            ("DELETE", "/api/lineup/carrier/1/program/a"),
            ("DELETE", "/api/lineup/carrier/1"),
            ("DELETE", "/api/lineup/carrier"),
            ("DELETE", "/api/lineup/input/rtmp"),
        ] {
            let g = s.ask(m, target, &[], "");
            assert_eq!(
                code_of(&g),
                (428, Some("precondition_required".into())),
                "{m} {target}: {}",
                g.body
            );
            assert!(g.body.contains("If-Match"), "{}", g.body);
        }
        let g = s.ask("DELETE", "/api/lineup/carrier/1/program/a", &[], "");
        assert!(g.body.contains("program a"), "{}", g.body);
        let mut doc = s.ask("GET", "/api/lineup", &[], "").json();
        doc["carrier"][0]["program"] = serde_json::json!([]);
        let g = s.json("PUT", "/api/lineup", &doc, &[]);
        assert_eq!(code_of(&g).0, 428, "{}", g.body);
        let g = s.json(
            "PATCH",
            "/api/lineup",
            &serde_json::json!({ "carrier": [] }),
            &[],
        );
        assert_eq!(code_of(&g).0, 428, "{}", g.body);
        assert_eq!(s.file(), LINEUP);
        // a dry run; a key removed; with If-Match
        let g = s.ask(
            "DELETE",
            "/api/lineup/carrier/1/program/a?dry_run=1",
            &[],
            "",
        );
        assert_ne!(g.code, 428, "{}", g.body);
        let g = s.ask("DELETE", "/api/lineup/carrier/1/program/a/video", &[], "");
        assert_ne!(g.code, 428, "{}", g.body);
        let etag = s.ask("GET", "/api/lineup", &[], "").etag.unwrap_or(etag);
        let g = s.ask(
            "DELETE",
            "/api/lineup/carrier/1/program/a",
            &[("If-Match", &etag)],
            "",
        );
        assert_ne!(g.code, 428, "{}", g.body);
    }

    /// Finding 15: conditional requests as HTTP has them (RFC 9110 §13). `If-Match` takes a
    /// weak tag (`W/"…"`) and a bare one; a 412 says the lineup changed and carries the
    /// current `ETag`; `HEAD` answers a GET route's head; `If-None-Match` is 304 on the
    /// lineup, `/api/state` and `/api/config`; a write's body names the ETag without HTTP's
    /// quotes.
    #[test]
    fn conditional_requests_are_http_s() {
        let s = server(true);
        let g = s.ask("GET", "/api/lineup", &[], "");
        let etag = g.etag.clone().unwrap();
        let bare = etag.trim_matches('"').to_owned();
        let p = serde_json::json!({ "long_name": "x" });
        let w = s.json(
            "PATCH",
            "/api/lineup/carrier/1/program/a",
            &p,
            &[("If-Match", &format!("W/{etag}"))],
        );
        assert_eq!(result_of(&w), (200, "applied".into(), true), "{}", w.body);
        let now = w.etag.clone().unwrap();
        assert_eq!(
            w.json()["etag"].as_str(),
            Some(now.trim_matches('"')),
            "the body's etag has no quotes"
        );
        let w = s.json(
            "PATCH",
            "/api/lineup/carrier/1/program/a",
            &serde_json::json!({ "long_name": "y" }),
            &[("If-Match", now.trim_matches('"'))],
        );
        assert_eq!(result_of(&w), (200, "applied".into(), true), "{}", w.body);
        let current = w.etag.clone().unwrap();
        let w = s.json(
            "PATCH",
            "/api/lineup/carrier/1/program/a",
            &p,
            &[("If-Match", &bare)],
        );
        assert_eq!(code_of(&w), (412, Some("precondition_failed".into())));
        assert!(w.body.contains("changed"), "{}", w.body);
        assert_eq!(w.etag.as_deref(), Some(current.as_str()));
        // HEAD
        let g = s.ask("GET", "/api/lineup", &[], "");
        let h = s.ask("HEAD", "/api/lineup", &[], "");
        assert_eq!((h.code, h.body.as_str()), (200, ""));
        assert_eq!(h.etag, g.etag);
        assert_eq!(
            h.header("Content-Length"),
            Some(g.body.len().to_string().as_str())
        );
        assert_eq!(s.ask("HEAD", "/healthz", &[], "").code, 200);
        // If-None-Match
        for target in [
            "/api/lineup",
            "/api/lineup/carrier/1",
            "/api/state",
            "/api/config",
        ] {
            let g = s.ask("GET", target, &[], "");
            let e = g
                .etag
                .clone()
                .unwrap_or_else(|| panic!("{target}: no ETag"));
            let n = s.ask("GET", target, &[("If-None-Match", &e)], "");
            assert_eq!((n.code, n.body.as_str()), (304, ""), "{target}");
            assert_eq!(n.etag.as_deref(), Some(e.as_str()), "{target}");
            let n = s.ask("GET", target, &[("If-None-Match", "\"other\"")], "");
            assert_eq!(n.code, 200, "{target}");
        }
    }

    /// Finding 16: an element by its place is counted from 1 everywhere, as in the URL (the
    /// report counted audio tracks from 0), and a DELETE by place, whose target moves when
    /// the list changes, must carry `If-Match`.
    #[test]
    fn places_count_from_1_and_a_delete_by_place_needs_if_match() {
        let s = server(true);
        let w = s.json(
            "PATCH",
            "/api/lineup/carrier/1/program/a",
            &serde_json::json!({ "audio": [ { "language": "eng" }, { "language": "spa" } ] }),
            &[],
        );
        let keys = w.json()["report"]["keys"].to_string();
        assert!(
            keys.contains("audio[1]") && keys.contains("audio[2]") && !keys.contains("audio[0]"),
            "{}",
            w.body
        );
        let g = s.ask("DELETE", "/api/lineup/carrier/1/program/a/audio/2", &[], "");
        assert_eq!(
            code_of(&g),
            (428, Some("precondition_required".into())),
            "{}",
            g.body
        );
    }

    /// Finding 19 of the review of 2026-12-06: the API answers alike. 415 has its own code;
    /// a POST that makes an element is 201 with its `Location`; a body that is not JSON is
    /// placed in the request body, and when it reads as TOML sent with no type, or as a word
    /// not quoted, the message says how to send it; a TOML whole lineup that does not parse
    /// is 400, not a reload's 422; the loader's messages name no Rust type.
    #[test]
    fn the_api_answers_alike() {
        let s = server(true);
        let g = s.ask(
            "PATCH",
            "/api/lineup/carrier/1/program/a",
            &[("Content-Type", "text/plain")],
            "{}",
        );
        assert_eq!(
            code_of(&g),
            (415, Some("unsupported_media_type".into())),
            "{}",
            g.body
        );
        // a POST that makes an element: 201, Location
        let i = serde_json::json!({ "id": "cam" });
        let g = s.json("POST", "/api/lineup/input/rtmp", &i, &[]);
        assert!(g.code == 201 || g.code == 422, "{}", g.body);
        let p = serde_json::json!({ "number": 2, "id": "b", "short_name": "B",
            "virtual_channel": "20.2", "source_id": 2,
            "video": { "format": "480i", "max_kbps": 4000 } });
        let g = s.json("POST", "/api/lineup/carrier/1/program", &p, &[]);
        if g.code == 201 {
            assert_eq!(
                g.header("Location"),
                Some("/api/lineup/carrier/1/program/b")
            );
        } else {
            // (this server adds no program: refused, and no Location)
            assert_eq!(g.code, 409, "{}", g.body);
        }
        let g = s.json(
            "POST",
            "/api/lineup/carrier/1/program/a/audio",
            &serde_json::json!({ "language": "eng" }),
            &[],
        );
        assert_eq!(g.code, 201, "{}", g.body);
        assert_eq!(
            g.header("Location"),
            Some("/api/lineup/carrier/1/program/a/audio/1")
        );
        // TOML with no type; a word not quoted
        let g = s.ask(
            "PUT",
            "/api/lineup",
            &[],
            "[[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n",
        );
        assert_eq!(code_of(&g), (400, Some("bad_body".into())), "{}", g.body);
        assert!(
            g.body.contains("request body") && g.body.contains("Content-Type: application/toml"),
            "{}",
            g.body
        );
        let g = s.ask(
            "PUT",
            "/api/lineup/carrier/1/program/a/short_name",
            &[("Content-Type", "application/x-www-form-urlencoded")],
            "NEWS",
        );
        assert_eq!(code_of(&g).0, 400, "{}", g.body);
        assert!(g.body.contains("\\\"NEWS\\\""), "{}", g.body);
        // TOML that does not parse: the request's fault
        let g = s.ask(
            "PUT",
            "/api/lineup",
            &[("Content-Type", "application/toml")],
            "[[carrier]\nid = 1\n",
        );
        assert_eq!(code_of(&g), (400, Some("bad_body".into())), "{}", g.body);
        assert!(g.body.contains("line 1"), "{}", g.body);
        // no Rust type in the loader's words
        let g = s.json(
            "PUT",
            "/api/lineup/carrier/1/program/a/number",
            &serde_json::json!("one"),
            &[],
        );
        assert_eq!(g.code, 422, "{}", g.body);
        assert!(
            !g.body.contains("u16") && g.body.contains("whole number"),
            "{}",
            g.body
        );
        let g = s.json(
            "PUT",
            "/api/lineup/carrier/1/program/a/short_name",
            &serde_json::json!("FAR TOO LONG"),
            &[],
        );
        assert!(!g.body.contains("UTF-16"), "{}", g.body);
    }

    /// Finding 9 of the review of 2026-12-06: several changes in one transaction, made on the
    /// file as every write is: `PATCH /api/lineup` with a JSON Patch (RFC 6902,
    /// `application/json-patch+json`) over the API's own key paths (an element by its id or
    /// its place, `-` for a list's end). One reload for all of it; a `test` that fails, or any
    /// operation that cannot be made, applies nothing; a program moved to another carrier is
    /// one `move`. A PUT of a program whose id another carrier has says how to move it.
    #[test]
    fn a_json_patch_is_one_reload() {
        const TWO: &str = "[[carrier]]\nid = 2\ndestination = \"udp://239.1.1.2:5000\"\n";
        let lineup: &'static str = Box::leak(format!("{LINEUP}{TWO}").into_boxed_str());
        let s = server_with(Opts { lineup, ..OPTS });
        let jp = |body: &Json, more: &[(&str, &str)]| {
            let mut h = vec![("Content-Type", "application/json-patch+json")];
            h.extend_from_slice(more);
            s.ask("PATCH", "/api/lineup", &h, &body.to_string())
        };
        let g = jp(
            &serde_json::json!([
                { "op": "test", "path": "/carrier/1/program/a/short_name", "value": "A" },
                { "op": "replace", "path": "/carrier/1/program/a/short_name", "value": "JP" },
                { "op": "add", "path": "/carrier/1/program/a/long_name", "value": "Patched" },
                { "op": "add", "path": "/carrier/1/program/a/audio", "value": [] },
                { "op": "add", "path": "/carrier/1/program/a/audio/-", "value": { "language": "eng" } },
                { "op": "copy", "from": "/carrier/1/program/a/audio/1",
                  "path": "/carrier/1/program/a/audio/-" },
                { "op": "remove", "path": "/carrier/1/program/a/audio/2" }
            ]),
            &[],
        );
        assert_eq!(result_of(&g), (200, "applied".into(), true), "{}", g.body);
        assert_eq!(
            g.json()["report"]["generation"],
            2,
            "one reload: {}",
            g.body
        );
        let f = s.file();
        assert!(
            f.contains("short_name = \"JP\"   # the name on the TV")
                && f.contains("long_name = \"Patched\""),
            "{f}"
        );
        assert_eq!(
            s.ask("GET", "/api/lineup/carrier/1/program/a/audio", &[], "")
                .json(),
            serde_json::json!([{ "language": "eng" }])
        );
        // a test that fails, an operation that cannot be made: nothing
        let g = jp(
            &serde_json::json!([
                { "op": "replace", "path": "/carrier/1/program/a/short_name", "value": "NO" },
                { "op": "test", "path": "/carrier/1/program/a/short_name", "value": "JP" }
            ]),
            &[],
        );
        assert_eq!(code_of(&g), (409, Some("test_failed".into())), "{}", g.body);
        assert!(g.body.contains("op 2"), "{}", g.body);
        let g = jp(
            &serde_json::json!([{ "op": "remove", "path": "/carrier/1/program/zz" }]),
            &[],
        );
        assert_eq!(code_of(&g).0, 404, "{}", g.body);
        let g = jp(
            &serde_json::json!([{ "op": "replace", "path": "carrier", "value": 1 }]),
            &[],
        );
        assert_eq!(code_of(&g), (400, Some("bad_body".into())), "{}", g.body);
        assert_eq!(s.file(), f, "nothing applied");
        // only the whole lineup takes a JSON Patch
        let g = s.ask(
            "PATCH",
            "/api/lineup/carrier/1",
            &[("Content-Type", "application/json-patch+json")],
            "[]",
        );
        assert_eq!(code_of(&g).0, 415, "{}", g.body);
        // a move, planned: one transaction, the program the same program
        let g = s.ask(
            "PATCH",
            "/api/lineup?dry_run=1",
            &[("Content-Type", "application/json-patch+json")],
            &serde_json::json!([
                { "op": "move", "from": "/carrier/1/program/a", "path": "/carrier/2/program/-" }
            ])
            .to_string(),
        );
        let r = g.json()["report"].to_string();
        assert!(r.contains("carrier[2]"), "{}", g.body);
        // a PUT of a program another carrier has: how to move it
        let a = s
            .ask("GET", "/api/lineup/carrier/1/program/a", &[], "")
            .json();
        let g = s.json("PUT", "/api/lineup/carrier/2/program/a", &a, &[]);
        assert!(
            g.json()["report"]["notes"]
                .to_string()
                .contains("[{\\\"op\\\": \\\"move\\\", \\\"from\\\": \\\"/carrier/1/program/a\\\""),
            "{}",
            g.body
        );
    }

    /// Finding 12 of the review of 2026-12-06 (GUIDE §15.1's own example, `…/audio/1`, was
    /// 404 when the track is inherited): `?resolved=1` on a part gives the value in force and
    /// where it is set (the program, its carrier, `[defaults]`, or the loader's default); a
    /// 404 of a key a program inherits says so and points to it.
    #[test]
    fn inherited_values_read_resolved() {
        const INHERIT: &str = "[defaults]\nvideo = { max_kbps = 6000, weight = 2.0 }\n\
             audio = [ { language = \"eng\" } ]\n\
             [[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n\
             video = { format = \"480i\" }\n\
             [[carrier.program]]\nnumber = 1\nid = \"a\"\nshort_name = \"A\"\n\
             virtual_channel = \"20.1\"\nsource_id = 1\nvideo = { weight = 3.0 }\n";
        let s = server_with(Opts {
            lineup: INHERIT,
            ..OPTS
        });
        let p = "/api/lineup/carrier/1/program/a";
        let g = s.ask("GET", &format!("{p}/audio/1"), &[], "");
        assert_eq!(code_of(&g).0, 404);
        assert!(
            g.body.contains("inherited") && g.body.contains("?resolved=1"),
            "{}",
            g.body
        );
        let g = s.ask("GET", &format!("{p}/audio/1?resolved=1"), &[], "");
        assert_eq!(g.code, 200, "{}", g.body);
        assert_eq!(
            g.json(),
            serde_json::json!({ "value": { "language": "eng" }, "from": "defaults" })
        );
        let g = s.ask("GET", &format!("{p}/video/format?resolved=1"), &[], "");
        assert_eq!(
            g.json(),
            serde_json::json!({ "value": "480i", "from": "carrier" })
        );
        let g = s.ask("GET", &format!("{p}/video?resolved=1"), &[], "");
        assert_eq!(
            g.json(),
            serde_json::json!({
                "value": { "format": "480i", "max_kbps": 6000, "weight": 3.0 },
                "from": { "format": "carrier", "max_kbps": "defaults", "weight": "program" }
            })
        );
        let g = s.ask("GET", &format!("{p}/video/preset?resolved=1"), &[], "");
        assert_eq!(
            g.json(),
            serde_json::json!({ "value": null, "from": "default" })
        );
        let g = s.ask("GET", &format!("{p}/short_name?resolved=1"), &[], "");
        assert_eq!(
            g.json(),
            serde_json::json!({ "value": "A", "from": "program" })
        );
    }

    /// Finding 14 of the review of 2026-12-06: a reload can be followed. Each reload (a write
    /// of the API, `POST /api/reload`) has an id in its report; `GET /api/reloads/{id}` gives
    /// its state and report, `GET /api/reloads` the last ones; an id the server no longer
    /// keeps is 404. (A started reload's 202 names it in `Location`: `control`'s test.)
    #[test]
    fn a_reload_is_kept_by_its_id() {
        let s = server(true);
        let w = s.json(
            "PATCH",
            "/api/lineup/carrier/1/program/a",
            &serde_json::json!({ "short_name": "ID" }),
            &[],
        );
        let id = w.json()["report"]["id"]
            .as_u64()
            .unwrap_or_else(|| panic!("{}", w.body));
        let r = s.ask("POST", "/api/reload", &[], "");
        let id2 = r.json()["id"].as_u64().unwrap();
        assert!(id2 > id);
        let g = s.ask("GET", &format!("/api/reloads/{id}"), &[], "");
        assert_eq!(g.code, 200, "{}", g.body);
        let j = g.json();
        assert_eq!(
            (
                j["id"].as_u64(),
                j["in_flight"].as_bool(),
                j["report"]["result"].as_str()
            ),
            (Some(id), Some(false), Some("applied")),
            "{}",
            g.body
        );
        let all = s.ask("GET", "/api/reloads", &[], "").json();
        let ids: Vec<u64> = all["reloads"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["id"].as_u64())
            .collect();
        assert_eq!(ids, vec![id2, id], "the newest first");
        assert_eq!(s.ask("GET", "/api/reloads/999", &[], "").code, 404);
        // a dry run is no reload: no id
        let d = s.ask("POST", "/api/reload?dry_run=1", &[], "");
        assert!(d.json()["id"].is_null(), "{}", d.body);
    }

    /// Findings 10 and 11 of the review of 2026-12-06: the report says what changes, what is
    /// wrong and what is refused as items a program can read (the path as segments and in the
    /// URL's form, the class, the program, whether it is added or removed, what viewers see),
    /// beside the lines for a person, which name removals as such.
    #[test]
    fn the_report_is_items_and_plain_lines() {
        let s = server(true);
        let w = s.json(
            "PATCH",
            "/api/lineup/carrier/1/program/a",
            &serde_json::json!({ "short_name": "IT" }),
            &[],
        );
        let c = &w.json()["report"]["changes"][0];
        assert_eq!(
            (
                c["path"].clone(),
                c["url"].as_str(),
                c["class"].as_str(),
                c["change"].as_str(),
                c["program"].as_str()
            ),
            (
                serde_json::json!(["carrier", "1", "program", "a", "short_name"]),
                Some("carrier/1/program/a/short_name"),
                Some("tables"),
                Some("changed"),
                Some("a")
            ),
            "{}",
            w.body
        );
        assert!(
            c["impact"]
                .as_str()
                .unwrap_or("")
                .contains("nothing on air"),
            "{c}"
        );
        // invalid: the error as an item, in the API's path and the file's line
        let w = s.json(
            "PUT",
            "/api/lineup/carrier/1/program/a/video/max_kbps",
            &1.into(),
            &[],
        );
        let e = &w.json()["report"]["errors"][0];
        assert_eq!(
            e["url"].as_str(),
            Some("carrier/1/program/a/video/max_kbps"),
            "{}",
            w.body
        );
        assert!(
            e["line"].as_u64().is_some() && e["message"].is_string(),
            "{e}"
        );
        // refused: items
        let c2 = serde_json::json!({ "id": 2, "destination": "udp://239.1.1.2:5000" });
        let w = s.json("POST", "/api/lineup/carrier", &c2, &[]);
        let r = &w.json()["report"]["refusals"];
        assert!(
            r.as_array()
                .is_some_and(|a| !a.is_empty() && a[0]["message"].is_string()),
            "{}",
            w.body
        );
        // a program taken off: said as removed, what viewers see
        let etag = s.ask("GET", "/api/lineup", &[], "").etag.unwrap();
        let w = s.ask(
            "DELETE",
            "/api/lineup/carrier/1/program/a?dry_run=1",
            &[("If-Match", &etag)],
            "",
        );
        let j = w.json();
        assert!(
            j["report"]["keys"]
                .to_string()
                .contains("removed: carrier[1].program[a]"),
            "{}",
            w.body
        );
        let c = &j["report"]["changes"][0];
        assert_eq!(c["change"], "removed", "{}", w.body);
        assert!(
            c["impact"].as_str().unwrap_or("").contains("off the air"),
            "{c}"
        );
    }

    /// Finding 18 of the review of 2026-12-06: `GET /api/config` is data: no value is a Rust
    /// `Debug` text (`OverloadPlan { … }`, `Hip(0)`, `DigitalTv`), times are in seconds, the
    /// spellings are the file's, a carrier's budget is items, and it has `lineup.*` and
    /// `listen.*` as SPEC §13.5.2 says.
    #[test]
    fn the_plan_reads_as_data() {
        let s = server(true);
        let c = s.ask("GET", "/api/config", &[], "").json();
        fn walk(v: &Json, at: &str, bad: &mut Vec<String>) {
            match v {
                Json::String(t)
                    if t.contains(" { ")
                        || t.ends_with(" }")
                        || t.contains("Some(")
                        || t.contains("Hip(")
                        || t.contains("Cuda(")
                        || t.chars().next().is_some_and(char::is_uppercase)
                            && t.chars().any(char::is_uppercase)
                            && !t.contains(' ')
                            && t.chars().skip(1).any(char::is_uppercase) =>
                {
                    bad.push(format!("{at}: {t}"));
                }
                Json::Object(o) => o
                    .iter()
                    .for_each(|(k, x)| walk(x, &format!("{at}.{k}"), bad)),
                Json::Array(a) => a
                    .iter()
                    .enumerate()
                    .for_each(|(i, x)| walk(x, &format!("{at}[{i}]"), bad)),
                _ => {}
            }
        }
        let mut bad = Vec::new();
        walk(&c, "", &mut bad);
        assert!(bad.is_empty(), "Debug text in /api/config: {bad:#?}");
        let p = &c["carriers"][0]["programs"][0];
        assert_eq!(p["service_type"], "digital_tv", "{p}");
        assert!(
            c["inputs"][0]["id"] == "studio" && c["inputs"][0]["kind"] == "rtmp",
            "{c}"
        );
        assert!(c["overload"]["recover_s"].is_number(), "{}", c["overload"]);
        assert!(c["carriers"][0]["budget"][0]["bps"].is_number(), "{c}");
        assert!(c["defaults_and_derived"][0]["key"].is_string(), "{c}");
        assert!(c["gpu"]["device"].is_string(), "{}", c["gpu"]);
        assert!(
            c["lineup"]["file"].is_string() && c["listen"].is_object(),
            "{c}"
        );
    }

    /// Finding 20 of the review of 2026-12-06 (seed drift): whether the seed's lineup is the
    /// lineup file's is compared parsed (a comment is no difference), is a gauge
    /// (`lineup_seed_differs`), and is said in a reload's report when the seed changed, not in
    /// every report after.
    #[test]
    fn a_seed_that_differs_is_a_gauge_and_said_once() {
        let s = server_with(Opts {
            seed: Some(LINEUP),
            ..OPTS
        });
        let gauge = || {
            s.ask("GET", "/api/metrics", &[], "")
                .body
                .lines()
                .find_map(|l| l.strip_prefix("lineup_seed_differs ").map(str::to_owned))
        };
        let notes = |g: &Got| g.json()["notes"].to_string();
        let r = s.ask("POST", "/api/reload", &[], "");
        assert!(!notes(&r).contains("seed"), "{}", r.body);
        assert_eq!(gauge().as_deref(), Some("0"));
        // the lineup changed by the API: differs, said once (the seed is new to the reloads)
        let w = s.json(
            "PATCH",
            "/api/lineup/carrier/1/program/a",
            &serde_json::json!({ "short_name": "API" }),
            &[],
        );
        assert_eq!(w.code, 200, "{}", w.body);
        let r = s.ask("POST", "/api/reload", &[], "");
        assert_eq!(gauge().as_deref(), Some("1"), "{}", r.body);
        let r = s.ask("POST", "/api/reload", &[], "");
        assert!(!notes(&r).contains("seed"), "routine: {}", r.body);
        // the seed as the file is, but for a comment: no difference
        std::fs::write(&s.seed, format!("# kept in the flake\n{}", s.file())).unwrap();
        let r = s.ask("POST", "/api/reload", &[], "");
        assert!(!notes(&r).contains("seed"), "{}", r.body);
        assert_eq!(gauge().as_deref(), Some("0"));
        // a new seed that differs: said in that reload's report
        std::fs::write(&s.seed, LINEUP.replace("\"A\"", "\"SEED\"")).unwrap();
        let r = s.ask("POST", "/api/reload", &[], "");
        assert!(
            notes(&r).contains("differs from the lineup in use"),
            "{}",
            r.body
        );
        assert_eq!(gauge().as_deref(), Some("1"));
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
        assert_eq!(w.json()["etag"].as_str(), Some(etag.trim_matches('"')));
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
         [[input.rtmp]]\nid = \"studio\"\n";

    /// Finding 4 (SPEC §13.5.5 "Comments and layout survive"): a JSON write is made on the
    /// parsed file as the least change that gives the new lineup. A whole-lineup PUT or a
    /// merge patch of the root that changes one value changes that value only (its comment
    /// stays); a new key goes in its place by the schema's order, indented as its
    /// neighbors; an inline table stays inline.
    #[test]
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

    /// SPEC §13.5.3 step 5 (a write whose reload is `unchanged` writes the file) and §13.4 (a
    /// file that gives the running plan is `unchanged`): a carrier's format that its one
    /// program does not take (it sets its own) changes the lineup and nothing on air. The
    /// dry run says `unchanged` with the key, and that no program uses it; the write writes
    /// the file, which is the lineup that runs after it. The owner's review, 2026-12-08: the
    /// Review box said "Nothing changes", offered no Apply, and the edit could not be saved.
    #[test]
    fn a_change_no_program_takes_is_written_with_nothing_on_air() {
        let s = server(true);
        let etag = s.ask("GET", "/api/lineup", &[], "").etag.unwrap();
        let ops = r#"[{"op": "add", "path": "/carrier/1/video", "value": {"format": "720p"}}]"#;
        let patch = [("Content-Type", "application/json-patch+json")];
        let d = s.ask("PATCH", "/api/lineup?dry_run=1", &patch, ops);
        assert_eq!(
            result_of(&d),
            (200, "unchanged".into(), false),
            "{}",
            d.body
        );
        let r = &d.json()["report"];
        assert_eq!(r["actions"], serde_json::json!([]), "{}", d.body);
        assert_eq!(
            r["changes"][0]["key"], "carrier[].video.format",
            "{}",
            d.body
        );
        assert_eq!(
            r["changes"][0]["impact"], "nothing on air; no program uses this carrier setting now",
            "{}",
            d.body
        );
        assert_eq!(s.file(), LINEUP, "a dry run wrote the file");
        let w = s.ask(
            "PATCH",
            "/api/lineup",
            &[patch[0], ("If-Match", &etag)],
            ops,
        );
        assert_eq!(result_of(&w), (200, "unchanged".into(), true), "{}", w.body);
        assert!(s.file().contains("720p"), "{}", s.file());
        let g = s.ask("GET", "/api/lineup/carrier/1/video/format", &[], "");
        assert_eq!((g.code, g.body.as_str()), (200, "\"720p\"\n"), "{}", g.body);
        assert_ne!(g.etag.as_deref(), Some(etag.as_str()), "the ETag stayed");
    }
}
