//! The OpenAPI document held to the code (SPEC §13.5.6): every route of the control API and
//! every operation of the document, both ways; every key of the lineup's schema and the
//! document's `Lineup` schema, with their JSON types; and a validator of the JSON Schema
//! keywords the document uses, by which the API's tests check every body they send and get.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value as Json;

/// The document, parsed.
pub fn doc() -> Json {
    serde_json::from_str(crate::control::OPENAPI).expect("the OpenAPI document is JSON")
}

/// The schema `$ref` names, or `s` itself.
fn resolve<'a>(doc: &'a Json, s: &'a Json) -> &'a Json {
    match s.get("$ref").and_then(Json::as_str) {
        Some(r) => {
            let name = r.trim_start_matches("#/components/schemas/");
            &doc["components"]["schemas"][name]
        }
        None => s,
    }
}

fn type_ok(t: &str, v: &Json) -> bool {
    match t {
        "object" => v.is_object(),
        "array" => v.is_array(),
        "string" => v.is_string(),
        "integer" => v.is_i64() || v.is_u64(),
        "number" => v.is_number(),
        "boolean" => v.is_boolean(),
        "null" => v.is_null(),
        _ => false,
    }
}

/// Whether `v` meets `schema` (with `$ref`s into `doc`): the keywords `type` (one or a
/// list), `enum`, `properties`, `required`, `additionalProperties` (a boolean or a schema),
/// `items`, `oneOf`, `minimum`, `maximum`. `Err`: where and why not.
pub fn validate(doc: &Json, schema: &Json, v: &Json, at: &str) -> Result<(), String> {
    let s = resolve(doc, schema);
    if let Some(one) = s.get("oneOf").and_then(Json::as_array) {
        let ok = one
            .iter()
            .filter(|x| validate(doc, x, v, at).is_ok())
            .count();
        if ok != 1 {
            return Err(format!("{at}: {ok} of the oneOf's schemas take {v}"));
        }
    }
    match s.get("type") {
        Some(Json::String(t)) if !type_ok(t, v) => {
            return Err(format!("{at}: {v} is not of type {t}"));
        }
        Some(Json::Array(ts)) if !ts.iter().any(|t| t.as_str().is_some_and(|t| type_ok(t, v))) => {
            return Err(format!("{at}: {v} is not of the types {ts:?}"));
        }
        _ => {}
    }
    if let Some(e) = s.get("enum").and_then(Json::as_array)
        && !e.contains(v)
    {
        return Err(format!("{at}: {v} is not one of {e:?}"));
    }
    if let (Some(min), Some(n)) = (s.get("minimum").and_then(Json::as_f64), v.as_f64())
        && n < min
    {
        return Err(format!("{at}: {n} under {min}"));
    }
    if let (Some(max), Some(n)) = (s.get("maximum").and_then(Json::as_f64), v.as_f64())
        && n > max
    {
        return Err(format!("{at}: {n} over {max}"));
    }
    if let Json::Object(o) = v {
        let props = s.get("properties").and_then(Json::as_object);
        for r in s
            .get("required")
            .and_then(Json::as_array)
            .into_iter()
            .flatten()
        {
            let r = r.as_str().unwrap_or("");
            if !o.contains_key(r) {
                return Err(format!("{at}: {r} is required"));
            }
        }
        for (k, x) in o {
            let here = format!("{at}.{k}");
            match props.and_then(|p| p.get(k)) {
                Some(ps) => validate(doc, ps, x, &here)?,
                None => match s.get("additionalProperties") {
                    Some(Json::Bool(false)) => {
                        return Err(format!("{here}: not a property of the schema"));
                    }
                    Some(a @ Json::Object(_)) => validate(doc, a, x, &here)?,
                    _ => {}
                },
            }
        }
    }
    if let (Json::Array(a), Some(items)) = (v, s.get("items")) {
        for (k, x) in a.iter().enumerate() {
            validate(doc, items, x, &format!("{at}[{k}]"))?;
        }
    }
    Ok(())
}

/// Checks a body the API answered `method path` (a template) with: the document must have
/// the status and the content type, and a JSON body must meet its schema.
pub fn check_answer(method: &str, template: &str, status: &str, content_type: &str, body: &str) {
    let doc = doc();
    let code = status.split_whitespace().next().unwrap_or("");
    let ct = content_type.split(';').next().unwrap_or("").trim();
    let responses = &doc["paths"][template][method.to_ascii_lowercase()]["responses"];
    assert!(
        responses.get(code).is_some(),
        "{method} {template}: status {code} is not in the document"
    );
    // (no body: a 304, a HEAD)
    if code == "304" || body.is_empty() && responses[code].get("content").is_none() {
        return;
    }
    let content = &responses[code]["content"];
    let key = content
        .as_object()
        .and_then(|c| {
            c.keys()
                .find(|k| k.split(';').next().unwrap_or("").trim() == ct)
        })
        .unwrap_or_else(|| panic!("{method} {template} {code}: {ct} is not in the document"));
    if ct.ends_with("json") {
        let v: Json = serde_json::from_str(body)
            .unwrap_or_else(|e| panic!("{method} {template} {code}: not JSON: {e}\n{body}"));
        validate(&doc, &content[key]["schema"], &v, "body")
            .unwrap_or_else(|e| panic!("{method} {template} {code}: {e}\n{body}"));
    }
}

/// The lineup's keys with their JSON types, from the loader's schema (the lineup's tables).
pub fn lineup_types() -> BTreeMap<String, &'static str> {
    let tables = crate::config::source::LINEUP_TABLES;
    crate::config::typed_keys()
        .into_iter()
        .filter(|(k, _)| {
            let top = k.split(['.', '[']).next().unwrap_or("");
            tables.contains(&top)
        })
        .collect()
}

/// The keys of a JSON schema with their types, named as [`lineup_types`] names them.
fn schema_types(doc: &Json, s: &Json, path: &str, out: &mut BTreeMap<String, String>) {
    let s = resolve(doc, s);
    let t = match s.get("type") {
        Some(Json::String(t)) => t.clone(),
        _ => "any".into(),
    };
    if !path.is_empty() {
        out.insert(path.to_owned(), t.clone());
    }
    if let Some(p) = s.get("properties").and_then(Json::as_object) {
        for (k, x) in p {
            let at = if path.is_empty() {
                k.clone()
            } else {
                format!("{path}.{k}")
            };
            schema_types(doc, x, &at, out);
        }
    }
    if let Some(items) = s.get("items") {
        schema_types(doc, items, &format!("{path}[]"), out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every route of the control API is an operation of the document, and every operation
    /// of the document is a route: neither can be added without the other.
    #[test]
    fn the_routes_are_the_document_s_operations() {
        let doc = doc();
        let ops: BTreeSet<(String, String)> = doc["paths"]
            .as_object()
            .unwrap()
            .iter()
            .flat_map(|(p, item)| {
                item.as_object()
                    .unwrap()
                    .keys()
                    .filter(|m| ["get", "put", "patch", "post", "delete"].contains(&m.as_str()))
                    .map(move |m| (m.to_ascii_uppercase(), p.clone()))
            })
            .collect();
        let routes: BTreeSet<(String, String)> = crate::control::ROUTES
            .iter()
            .map(|r| (r.method.to_owned(), r.path.to_owned()))
            .collect();
        assert_eq!(
            routes.difference(&ops).collect::<Vec<_>>(),
            Vec::<&(String, String)>::new(),
            "routes the document does not have"
        );
        assert_eq!(
            ops.difference(&routes).collect::<Vec<_>>(),
            Vec::<&(String, String)>::new(),
            "operations of the document that are no route"
        );
        assert_eq!(doc["openapi"], "3.1.0");
    }

    /// Every route's query parameters ([`crate::control::Route::query`]) are its operation's
    /// in the document, with the same values, and the operation has no other: a parameter the
    /// document lists is one the dispatch takes, and one it takes is documented.
    #[test]
    fn the_routes_queries_are_the_document_s() {
        let doc = doc();
        for r in crate::control::ROUTES {
            let op = &doc["paths"][r.path][r.method.to_ascii_lowercase()];
            let documented: BTreeMap<String, Vec<String>> = op["parameters"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|p| p["in"] == "query")
                .map(|p| {
                    let values = p["schema"]["enum"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect();
                    (p["name"].as_str().unwrap().to_owned(), values)
                })
                .collect();
            let taken: BTreeMap<String, Vec<String>> = r
                .query
                .iter()
                .map(|p| {
                    (
                        p.name.to_owned(),
                        p.values.iter().map(|v| (*v).to_owned()).collect(),
                    )
                })
                .collect();
            assert_eq!(documented, taken, "{} {}", r.method, r.path);
        }
    }

    /// Every key of the lineup's tables in the loader's schema is in the document's `Lineup`
    /// schema with its JSON type, and the schema has no other key.
    #[test]
    fn the_lineup_schema_is_the_loader_s() {
        let doc = doc();
        let mut got = BTreeMap::new();
        schema_types(&doc, &doc["components"]["schemas"]["Lineup"], "", &mut got);
        let want: BTreeMap<String, String> = lineup_types()
            .into_iter()
            .map(|(k, t)| (k, t.to_owned()))
            .collect();
        let missing: Vec<_> = want.iter().filter(|(k, _)| !got.contains_key(*k)).collect();
        let extra: Vec<_> = got.iter().filter(|(k, _)| !want.contains_key(*k)).collect();
        let wrong: Vec<_> = want
            .iter()
            .filter_map(|(k, t)| {
                let g = got.get(k)?;
                (g != t && t != "any").then_some((k, t, g))
            })
            .collect();
        assert!(
            missing.is_empty() && extra.is_empty() && wrong.is_empty(),
            "not in the document: {missing:#?}\nnot in the schema: {extra:#?}\n\
             types (schema, document): {wrong:#?}"
        );
    }

    /// The validator itself, both ways.
    #[test]
    fn the_validator_accepts_and_refuses() {
        let doc = doc();
        let report = serde_json::json!({ "$ref": "#/components/schemas/Report" });
        let good = crate::reload::Report::no_file(0).json();
        validate(&doc, &report, &good, "r").unwrap();
        let mut bad = good.clone();
        bad["result"] = "maybe".into();
        assert!(validate(&doc, &report, &bad, "r").is_err());
        let mut extra = good;
        extra["more"] = 1.into();
        assert!(validate(&doc, &report, &extra, "r").is_err());
    }

    /// Prints the lineup's keys and types (the input of the document's first draft).
    #[test]
    #[ignore = "prints, checks nothing"]
    #[allow(clippy::print_stdout, reason = "its output is the point")]
    fn print_lineup_types() {
        println!("{}", serde_json::to_string_pretty(&lineup_types()).unwrap());
    }
}
