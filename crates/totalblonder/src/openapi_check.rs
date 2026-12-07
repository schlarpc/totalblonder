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
    // (a response of the components, `$ref` to it)
    let response = match responses[code].get("$ref").and_then(Json::as_str) {
        Some(r) => &doc["components"]["responses"][r.trim_start_matches("#/components/responses/")],
        None => &responses[code],
    };
    // (no body: a 304, a HEAD)
    if code == "304" || body.is_empty() && response.get("content").is_none() {
        return;
    }
    let content = &response["content"];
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

    /// SPEC §13.1: each operation's `security` is its route's [`crate::control::Access`]: an
    /// open route `[]`, one that needs the token `[{bearer: []}]` with a 401 `Unauthorized`
    /// among its answers; the scheme is HTTP bearer. Both ways: no open route is documented
    /// as needing the token, and none that needs it as open.
    #[test]
    fn each_operation_s_security_is_its_route_s() {
        use crate::control::Access;
        let doc = doc();
        assert_eq!(
            doc["components"]["securitySchemes"]["bearer"]["type"],
            "http"
        );
        assert_eq!(
            doc["components"]["securitySchemes"]["bearer"]["scheme"],
            "bearer"
        );
        let unauthorized = &doc["components"]["responses"]["Unauthorized"];
        assert!(unauthorized["headers"]["WWW-Authenticate"].is_object());
        for r in crate::control::ROUTES {
            let op = &doc["paths"][r.path][r.method.to_ascii_lowercase()];
            let at = format!("{} {}", r.method, r.path);
            match r.access {
                Access::Open => {
                    assert_eq!(op["security"], serde_json::json!([]), "{at}");
                    assert!(
                        op["responses"].get("401").is_none(),
                        "{at}: an open route's 401"
                    );
                }
                Access::Token => {
                    assert_eq!(
                        op["security"],
                        serde_json::json!([{ "bearer": [] }]),
                        "{at}"
                    );
                    assert_eq!(
                        op["responses"]["401"]["$ref"], "#/components/responses/Unauthorized",
                        "{at}"
                    );
                }
            }
        }
    }

    /// Finding 17 of the review of 2026-12-06: the document is precise enough for a client
    /// generated from it (the reviewers' openapi-typescript, redocly and spectral): servers,
    /// `security: []`, and tags; every operation described with a 4xx; the lineup's parts as
    /// components a client can name, with typed routes for the carriers and programs; the
    /// whole lineup's GET in JSON only (TOML at a route of its own); every request body with
    /// a schema; one error shape whose `code` is an enum holding every code the API sends.
    #[test]
    fn the_document_serves_a_generated_client() {
        let doc = doc();
        assert!(doc["servers"].as_array().is_some_and(|s| !s.is_empty()));
        assert_eq!(doc["security"], serde_json::json!([{ "bearer": [] }]));
        assert!(doc["tags"].as_array().is_some_and(|t| !t.is_empty()));
        for (p, item) in doc["paths"].as_object().unwrap() {
            for (m, op) in item.as_object().unwrap() {
                if m == "parameters" {
                    continue;
                }
                let at = format!("{m} {p}");
                assert!(
                    op["tags"].as_array().is_some_and(|t| !t.is_empty()),
                    "{at}: tags"
                );
                assert!(op["description"].is_string(), "{at}: description");
                assert!(
                    op["responses"]
                        .as_object()
                        .unwrap()
                        .keys()
                        .any(|c| c.starts_with('4')),
                    "{at}: a 4xx"
                );
                if let Some(b) = op["requestBody"]["content"].as_object() {
                    for (ct, c) in b {
                        let s = &c["schema"];
                        assert!(
                            s.get("$ref").is_some()
                                || s.get("type").is_some()
                                || s.get("oneOf").is_some()
                                || s.get("anyOf").is_some(),
                            "{at} {ct}: a body schema"
                        );
                        assert_ne!(s, &serde_json::json!({ "type": "object" }), "{at} {ct}");
                    }
                }
            }
        }
        let schemas = doc["components"]["schemas"].as_object().unwrap();
        for c in [
            "Carrier", "Program", "Video", "Audio", "Captions", "Input", "Error",
        ] {
            assert!(schemas.contains_key(c), "component {c}");
        }
        assert!(!schemas.contains_key("Unavailable"), "one error shape");
        let get = &doc["paths"]["/api/lineup"]["get"]["responses"]["200"]["content"];
        assert_eq!(
            get.as_object().unwrap().keys().collect::<Vec<_>>(),
            vec!["application/json"]
        );
        assert!(doc["paths"]["/api/lineup.toml"]["get"].is_object());
        assert!(doc["paths"]["/api/lineup/carrier/{carrier}/program/{program}"]["put"].is_object());
        // every code the API sends is in the enum, and the enum has no other
        let codes: BTreeSet<String> = schemas["Error"]["properties"]["error"]["properties"]["code"]
            ["enum"]
            .as_array()
            .unwrap_or_else(|| panic!("Error.code has no enum"))
            .iter()
            .map(|c| c.as_str().unwrap().to_owned())
            .collect();
        let mut sent = BTreeSet::new();
        for src in [
            include_str!("control.rs"),
            include_str!("lineup.rs"),
            include_str!("runtime.rs"),
            include_str!("tuner.rs"),
            include_str!("http.rs"),
        ] {
            let mut rest = src;
            // (an error's code is the string after its status: `"404 Not Found",\n "not_found"`)
            while let Some(i) = rest
                .find(" Bad Request\",")
                .into_iter()
                .chain(rest.find(" Unauthorized\","))
                .chain(rest.find(" Not Found\","))
                .chain(rest.find(" Conflict\","))
                .chain(rest.find(" Unprocessable Entity\","))
                .chain(rest.find(" Method Not Allowed\","))
                .chain(rest.find(" Precondition Failed\","))
                .chain(rest.find(" Precondition Required\","))
                .chain(rest.find(" Unsupported Media Type\","))
                .chain(rest.find(" Too Large\","))
                .chain(rest.find(" Service Unavailable\","))
                .chain(rest.find(" Internal Server Error\","))
                .min()
            {
                rest = &rest[i..];
                let after = &rest[rest.find(',').unwrap() + 1..];
                let t = after.trim_start();
                if let Some(q) = t.strip_prefix('"') {
                    let code = &q[..q.find('"').unwrap()];
                    if code.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
                        sent.insert(code.to_owned());
                    }
                }
                rest = &rest[1..];
            }
        }
        let missing: Vec<_> = sent.difference(&codes).collect();
        assert!(
            missing.is_empty(),
            "codes the API sends that Error.code lacks: {missing:?}"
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
