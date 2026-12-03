//! The m2 fake's Lambda calls that `sam sync`'s code sync flows make (restJson):
//! `GetFunction`, `UpdateFunctionCode`, `UpdateFunctionConfiguration` (Layers),
//! `PublishVersion`, `UpdateAlias`, and the layer calls `ListLayerVersions`,
//! `GetLayerVersion`, `PublishLayerVersion`, `DeleteLayerVersion`.
//!
//! State (case.json `seed.lambda`, shared with `lambda_invoke.rs`):
//! `{"functions": {"<name>": {"CodeSha256": "<b64>", "Layers": ["<layer version arn>"],
//!   "ImageUri": "<uri>", "version": 0}},
//!   "layers": {"<layer name>": [{"Version": 1, "CodeSha256": "<b64>"}]}}`.
//! A function or layer is found by name or ARN; an unknown one is Lambda's 404
//! `ResourceNotFoundException`. Every update completes at once (`LastUpdateStatus:
//! Successful`), so the `function_updated` waiter returns on its first poll.
//!
//! A request body's `ZipFile` (base64 zip bytes) is logged as [`zip_digest`]: the entries'
//! names, unix modes and content hashes, which both sides produce the same however the zip
//! was written (timestamps, compression).

use super::super::*;

const REGION: &str = "us-east-1";

fn function_arn(name: &str) -> String {
    format!("arn:aws:lambda:{REGION}:{ACCOUNT}:function:{name}")
}

fn layer_arn(name: &str) -> String {
    format!("arn:aws:lambda:{REGION}:{ACCOUNT}:layer:{name}")
}

/// `name`, or the name inside a function / layer (version) ARN.
fn short_name(s: &str) -> String {
    let parts: Vec<&str> = s.split(':').collect();
    match parts.as_slice() {
        ["arn", _, "lambda", _, _, "function" | "layer", name, ..] => (*name).to_owned(),
        [name, ..] => (*name).to_owned(),
        [] => String::new(),
    }
}

fn not_found(what: &str) -> Response {
    rest_json_err(404, "ResourceNotFoundException", what)
}

fn sha_b64(data: &[u8]) -> String {
    use base64::Engine;
    use sha2::Digest;
    base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(data))
}

fn config(name: &str, f: &Value) -> Value {
    let mut cfg = json!({
        "FunctionName": name,
        "FunctionArn": function_arn(name),
        "Runtime": "python3.12",
        "Role": format!("arn:aws:iam::{ACCOUNT}:role/{name}-role"),
        "Handler": "app.handler",
        "CodeSize": 1024,
        "CodeSha256": f["CodeSha256"].as_str().unwrap_or("bTI="),
        "Version": "$LATEST",
        "State": "Active",
        "LastUpdateStatus": "Successful",
        "PackageType": if f.get("ImageUri").is_some() { "Image" } else { "Zip" },
    });
    if let Some(ls) = f["Layers"].as_array() {
        let ls: Vec<Value> = ls
            .iter()
            .map(|a| json!({"Arn": a, "CodeSize": 1024}))
            .collect();
        cfg["Layers"] = json!(ls);
    }
    cfg
}

/// The decoded zip's entries, `name:mode:sha8` sorted by name, or `<not a zip>`.
pub(crate) fn zip_digest(b64: &str) -> String {
    use base64::Engine;
    use sha2::Digest;
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) else {
        return "<zip: not base64>".into();
    };
    let Ok(mut z) = zip::ZipArchive::new(std::io::Cursor::new(bytes)) else {
        return "<zip: not a zip>".into();
    };
    let mut entries = Vec::new();
    for i in 0..z.len() {
        let Ok(mut f) = z.by_index(i) else { continue };
        let mut data = Vec::new();
        let _ = f.read_to_end(&mut data);
        let mode = f
            .unix_mode()
            .map_or("-".to_owned(), |m| format!("{:o}", m & 0o777));
        let h = hex::encode(sha2::Sha256::digest(&data));
        let name = sam_common::zip_name::decode(f.name_raw(), f.flags().as_u16());
        entries.push(format!("{name}:{mode}:{}", &h[..8]));
    }
    entries.sort();
    format!("<zip {}>", entries.join(","))
}

/// A logged request body with any `ZipFile` / `Content.ZipFile` replaced by its digest.
pub(crate) fn redact_body(body: &[u8]) -> Option<Vec<u8>> {
    let mut v: Value = serde_json::from_slice(body).ok()?;
    let mut hit = false;
    if let Some(z) = v.get_mut("ZipFile") {
        *z = json!(zip_digest(z.as_str().unwrap_or("")));
        hit = true;
    }
    if let Some(z) = v.get_mut("Content").and_then(|c| c.get_mut("ZipFile")) {
        *z = json!(zip_digest(z.as_str().unwrap_or("")));
        hit = true;
    }
    hit.then(|| v.to_string().into_bytes())
}

/// Handles the sync calls; `None` for anything else.
pub(crate) fn handle(req: &Request, state: &mut Value) -> Option<Response> {
    let path = url_decode(&req.path);
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let body = body_json(req);
    if !state["functions"].is_object() {
        state["functions"] = json!({});
    }
    if !state["layers"].is_object() {
        state["layers"] = json!({});
    }
    Some(match (req.method.as_str(), parts.as_slice()) {
        ("GET", ["2015-03-31", "functions", f]) => {
            let name = short_name(f);
            let Some(func) = state["functions"].get(&name) else {
                return Some(not_found(&format!(
                    "Function not found: {}",
                    function_arn(&name)
                )));
            };
            let mut out = json!({"Configuration": config(&name, func)});
            out["Code"] = match func["ImageUri"].as_str() {
                Some(u) => json!({"RepositoryType": "ECR", "ImageUri": u}),
                None => json!({"RepositoryType": "S3", "Location": "https://m2.invalid/code.zip"}),
            };
            json_ok(200, &out)
        }
        ("PUT", ["2015-03-31", "functions", f, "code"]) => {
            let name = short_name(f);
            let Some(func) = state["functions"].get_mut(&name) else {
                return Some(not_found(&format!(
                    "Function not found: {}",
                    function_arn(&name)
                )));
            };
            if let Some(z) = body["ZipFile"].as_str() {
                use base64::Engine;
                let data = base64::engine::general_purpose::STANDARD
                    .decode(z)
                    .unwrap_or_default();
                func["CodeSha256"] = json!(sha_b64(&data));
            } else if let Some(k) = body["S3Key"].as_str() {
                func["CodeSha256"] = json!(sha_b64(k.as_bytes()));
            } else if let Some(u) = body["ImageUri"].as_str() {
                func["ImageUri"] = json!(u);
            }
            let f = func.clone();
            json_ok(200, &config(&name, &f))
        }
        ("PUT", ["2015-03-31", "functions", f, "configuration"]) => {
            let name = short_name(f);
            let Some(func) = state["functions"].get_mut(&name) else {
                return Some(not_found(&format!(
                    "Function not found: {}",
                    function_arn(&name)
                )));
            };
            if let Some(l) = body.get("Layers") {
                func["Layers"] = l.clone();
            }
            let f = func.clone();
            json_ok(200, &config(&name, &f))
        }
        ("POST", ["2015-03-31", "functions", f, "versions"]) => {
            let name = short_name(f);
            let Some(func) = state["functions"].get_mut(&name) else {
                return Some(not_found(&format!(
                    "Function not found: {}",
                    function_arn(&name)
                )));
            };
            let v = func["version"].as_u64().unwrap_or(0) + 1;
            func["version"] = json!(v);
            let f = func.clone();
            let mut cfg = config(&name, &f);
            cfg["Version"] = json!(v.to_string());
            cfg["FunctionArn"] = json!(format!("{}:{v}", function_arn(&name)));
            json_ok(201, &cfg)
        }
        ("PUT", ["2015-03-31", "functions", f, "aliases", alias]) => {
            let name = short_name(f);
            let Some(func) = state["functions"].get_mut(&name) else {
                return Some(not_found(&format!(
                    "Function not found: {}",
                    function_arn(&name)
                )));
            };
            let v = body["FunctionVersion"].clone();
            func["aliases"][*alias] = v.clone();
            json_ok(
                200,
                &json!({
                    "AliasArn": format!("{}:{alias}", function_arn(&name)),
                    "Name": alias,
                    "FunctionVersion": v,
                }),
            )
        }
        ("GET", ["2018-10-31", "layers", l, "versions"]) => {
            let name = short_name(l);
            let versions: Vec<Value> = state["layers"][&name]
                .as_array()
                .into_iter()
                .flatten()
                .rev()
                .map(|v| {
                    json!({
                        "LayerVersionArn": format!("{}:{}", layer_arn(&name), v["Version"]),
                        "Version": v["Version"],
                    })
                })
                .collect();
            json_ok(200, &json!({"LayerVersions": versions}))
        }
        ("GET", ["2018-10-31", "layers", l, "versions", n]) => {
            let name = short_name(l);
            // A `sam local` layer-download seed (`lambda_layers.rs`: versions keyed by
            // number under the layer ARN) answers its own GetLayerVersion.
            if !state["layers"][&name].is_array()
                && state["layers"]
                    .as_object()
                    .is_some_and(|m| m.values().any(Value::is_object))
            {
                return None;
            }
            let found = state["layers"][&name]
                .as_array()
                .into_iter()
                .flatten()
                .find(|v| v["Version"].as_u64().is_some_and(|x| x.to_string() == *n))
                .cloned();
            match found {
                Some(v) => json_ok(
                    200,
                    &json!({
                        "LayerArn": layer_arn(&name),
                        "LayerVersionArn": format!("{}:{n}", layer_arn(&name)),
                        "Version": v["Version"],
                        "Content": {"CodeSha256": v["CodeSha256"].as_str().unwrap_or("bTI="), "CodeSize": 1024},
                    }),
                ),
                None => not_found("The resource you requested does not exist."),
            }
        }
        ("POST", ["2018-10-31", "layers", l, "versions"]) => {
            let name = short_name(l);
            use base64::Engine;
            let data = base64::engine::general_purpose::STANDARD
                .decode(body["Content"]["ZipFile"].as_str().unwrap_or(""))
                .unwrap_or_default();
            if !state["layers"][&name].is_array() {
                state["layers"][&name] = json!([]);
            }
            let list = state["layers"][&name].as_array_mut().expect("array");
            let v = list
                .iter()
                .filter_map(|v| v["Version"].as_u64())
                .max()
                .unwrap_or(0)
                + 1;
            list.push(json!({"Version": v, "CodeSha256": sha_b64(&data)}));
            json_ok(
                201,
                &json!({
                    "LayerArn": layer_arn(&name),
                    "LayerVersionArn": format!("{}:{v}", layer_arn(&name)),
                    "Version": v,
                    "CompatibleRuntimes": body["CompatibleRuntimes"],
                }),
            )
        }
        ("DELETE", ["2018-10-31", "layers", l, "versions", n]) => {
            let name = short_name(l);
            if let Some(list) = state["layers"][&name].as_array_mut() {
                list.retain(|v| v["Version"].as_u64().is_none_or(|x| x.to_string() != *n));
            }
            (204, Vec::new(), Vec::new())
        }
        _ => return None,
    })
}
