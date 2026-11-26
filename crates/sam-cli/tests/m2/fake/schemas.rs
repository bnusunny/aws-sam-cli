//! The m2 fake's `schemas` service (EventBridge Schemas, restJson): the registry and schema
//! calls `sam remote test-event` makes.
//!
//! State (case.json `seed.schemas`, compared with `state: ["schemas"]`):
//! `{"registries": {"<registry>": {"schemas": {"<schema>": {"Type": "OpenApi3",
//!   "Versions": {"1": <content>, ...}}}}}}`. Content is stored as sent (a string); a seed
//! may give it as a JSON object, which is served compactly serialized. The latest version
//! is the highest number; `ListSchemaVersions` lists the versions in stored order. `GetDiscoveredSchema` answers a fixed OpenAPI 3 document.

use super::*;

pub(super) fn handle(req: &Request, state: &mut Value) -> Response {
    let path = url_decode(&req.path);
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let body = body_json(req);
    if !state["registries"].is_object() {
        state["registries"] = json!({});
    }
    match (req.method.as_str(), parts.as_slice()) {
        ("POST", ["v1", "discover"]) => json_ok(200, &json!({"Content": DISCOVERED})),
        ("GET", ["v1", "registries", "name", r]) => match state["registries"].get(*r) {
            Some(_) => json_ok(200, &registry(r)),
            None => not_found(&format!("Registry with name {r} does not exist.")),
        },
        ("POST", ["v1", "registries", "name", r]) => {
            if state["registries"].get(*r).is_some() {
                return rest_json_err(
                    409,
                    "ConflictException",
                    &format!("Registry with name {r} already exists."),
                );
            }
            state["registries"][*r] = json!({"schemas": {}});
            json_ok(201, &registry(r))
        }
        (m, ["v1", "registries", "name", r, "schemas", "name", s, rest @ ..]) => {
            // `seed.schemas.page_size`: ListSchemaVersions pages (`NextToken` = next index).
            let page = state["page_size"]
                .as_u64()
                .filter(|n| *n > 0)
                .map(|n| n as usize);
            let Some(reg) = state["registries"].get_mut(*r) else {
                return not_found(&format!("Registry with name {r} does not exist."));
            };
            if !reg["schemas"].is_object() {
                reg["schemas"] = json!({});
            }
            let schemas = &mut reg["schemas"];
            let missing = || not_found(&format!("Schema with name {s} does not exist."));
            match (m, rest) {
                ("GET", []) => match schemas.get(*s) {
                    Some(sc) => {
                        let (v, content) = latest(sc);
                        json_ok(
                            200,
                            &json!({
                                "Content": content,
                                "SchemaArn": schema_arn(r, s),
                                "SchemaName": s,
                                "SchemaVersion": v,
                                "Type": sc["Type"].as_str().unwrap_or("OpenApi3"),
                                "Tags": {},
                            }),
                        )
                    }
                    None => missing(),
                },
                ("POST", []) => {
                    let ty = body["Type"].as_str().unwrap_or("OpenApi3").to_owned();
                    schemas[*s] = json!({"Type": ty, "Versions": {"1": body["Content"]}});
                    json_ok(201, &summary(r, s, "1", &ty))
                }
                ("PUT", []) => match schemas.get_mut(*s) {
                    Some(sc) => {
                        let next = versions(sc).last().map(|n| n + 1).unwrap_or(1).to_string();
                        if let Some(t) = body["Type"].as_str() {
                            sc["Type"] = json!(t);
                        }
                        sc["Versions"][next.as_str()] = body["Content"].clone();
                        let ty = sc["Type"].as_str().unwrap_or("OpenApi3").to_owned();
                        json_ok(200, &summary(r, s, &next, &ty))
                    }
                    None => missing(),
                },
                ("DELETE", []) => match schemas.as_object_mut().and_then(|o| o.remove(*s)) {
                    Some(_) => (204, Vec::new(), Vec::new()),
                    None => missing(),
                },
                ("GET", ["versions"]) => match schemas.get(*s) {
                    Some(sc) => {
                        let ty = sc["Type"].as_str().unwrap_or("OpenApi3");
                        // In stored (seed, then creation) order, not sorted: what
                        // `limit_versions` takes as "oldest" is the first one listed.
                        let stored: Vec<String> = sc["Versions"]
                            .as_object()
                            .into_iter()
                            .flatten()
                            .map(|(k, _)| k.clone())
                            .collect();
                        let list: Vec<Value> = stored
                            .into_iter()
                            .map(|v| {
                                json!({
                                    "SchemaArn": schema_arn(r, s),
                                    "SchemaName": s,
                                    "SchemaVersion": v.to_string(),
                                    "Type": ty,
                                })
                            })
                            .collect();
                        let q = parse_form(&req.query);
                        let from = get(&q, "nextToken")
                            .and_then(|t| t.parse::<usize>().ok())
                            .unwrap_or(0)
                            .min(list.len());
                        let to = page.map_or(list.len(), |n| (from + n).min(list.len()));
                        let mut resp = json!({"SchemaVersions": list[from..to]});
                        if to < list.len() {
                            resp["NextToken"] = json!(to.to_string());
                        }
                        json_ok(200, &resp)
                    }
                    None => missing(),
                },
                ("DELETE", ["version", v]) => {
                    let removed = schemas
                        .get_mut(*s)
                        .and_then(|sc| sc["Versions"].as_object_mut())
                        .and_then(|o| o.remove(*v));
                    match removed {
                        Some(_) => (204, Vec::new(), Vec::new()),
                        None => not_found(&format!("Schema version {v} of {s} does not exist.")),
                    }
                }
                _ => unsupported(req),
            }
        }
        _ => unsupported(req),
    }
}

const DISCOVERED: &str = r#"{"openapi":"3.0.0","info":{"version":"1.0.0","title":"Event"},"paths":{},"components":{"schemas":{"Event":{"type":"object"}}}}"#;

fn not_found(msg: &str) -> Response {
    (
        404,
        vec![
            ("Content-Type".into(), "application/json".into()),
            ("x-amzn-ErrorType".into(), "NotFoundException".into()),
        ],
        json!({"Code": "NotFoundException", "Message": msg})
            .to_string()
            .into_bytes(),
    )
}

fn unsupported(req: &Request) -> Response {
    rest_json_err(
        400,
        "UnknownOperationException",
        &format!(
            "m2 fake: unsupported schemas request {} {}",
            req.method, req.path
        ),
    )
}

fn registry(r: &str) -> Value {
    json!({
        "RegistryArn": format!("arn:aws:schemas:us-east-1:{ACCOUNT}:registry/{r}"),
        "RegistryName": r,
        "Tags": {},
    })
}

fn schema_arn(r: &str, s: &str) -> String {
    format!("arn:aws:schemas:us-east-1:{ACCOUNT}:schema/{r}/{s}")
}

fn summary(r: &str, s: &str, v: &str, ty: &str) -> Value {
    json!({
        "SchemaArn": schema_arn(r, s),
        "SchemaName": s,
        "SchemaVersion": v,
        "Type": ty,
        "Tags": {},
    })
}

/// Version numbers, ascending.
fn versions(sc: &Value) -> Vec<u64> {
    let mut v: Vec<u64> = sc["Versions"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, _)| k.parse().ok())
        .collect();
    v.sort_unstable();
    v
}

/// The latest version and its content as a string.
fn latest(sc: &Value) -> (String, String) {
    let v = versions(sc).last().copied().unwrap_or(1).to_string();
    let content = match &sc["Versions"][v.as_str()] {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    };
    (v, content)
}
