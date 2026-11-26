//! The m2 fake's `sar` service (restJson, signing name `serverlessrepo`): the calls
//! `sam publish` makes. State: case.json `seed.serverlessrepo`:
//!
//! ```json
//! {"applications": [{"ApplicationId": "arn:...:applications/app", "Name": "app",
//!                    "Author": "...", "Description": "...", "Versions": ["0.0.1"]}]}
//! ```
//!
//! - `POST /applications` (CreateApplication): 409 `ConflictException` when an application
//!   of that name exists (the message carries its ARN, as SAR's does, unless the seeded
//!   application has a `ConflictMessage`); 400
//!   `BadRequestException` "Invalid S3 URI" when a function's `CodeUri` in the template
//!   body is not an `s3://` URI; else stores the application (and its first version).
//! - `PATCH /applications/{id}` (UpdateApplication), `PUT /applications/{id}/versions/{v}`
//!   (CreateApplicationVersion, 409 on an existing version), `GET /applications/{id}`
//!   (GetApplication, `?semanticVersion=` 404 when absent).
//!
//! Stored applications keep the request's metadata fields (PascalCase) and a `Versions`
//! list; template bodies are not stored (compare them through `requests`).

use super::*;

const META: &[(&str, &str)] = &[
    ("author", "Author"),
    ("description", "Description"),
    ("homePageUrl", "HomePageUrl"),
    ("labels", "Labels"),
    ("licenseBody", "LicenseBody"),
    ("licenseUrl", "LicenseUrl"),
    ("name", "Name"),
    ("readmeBody", "ReadmeBody"),
    ("readmeUrl", "ReadmeUrl"),
    ("sourceCodeUrl", "SourceCodeUrl"),
    ("spdxLicenseId", "SpdxLicenseId"),
];

fn app_arn(name: &str) -> String {
    format!("arn:aws:serverlessrepo:us-east-1:{ACCOUNT}:applications/{name}")
}

fn apps(state: &mut Value) -> &mut Vec<Value> {
    if !state["applications"].is_array() {
        state["applications"] = json!([]);
    }
    state["applications"].as_array_mut().expect("array")
}

fn find<'a>(state: &'a mut Value, id: &str) -> Option<&'a mut Value> {
    apps(state).iter_mut().find(|a| a["ApplicationId"] == id)
}

/// The application as SAR returns it (camelCase), without template or versions.
fn app_json(app: &Value, version: Option<&str>) -> Value {
    let mut out = json!({
        "applicationId": app["ApplicationId"],
        "creationTime": "2024-05-06T07:08:09.000Z",
    });
    for (wire, key) in META {
        if !app[*key].is_null() && *key != "LicenseBody" && *key != "ReadmeBody" {
            out[*wire] = app[*key].clone();
        }
    }
    if let Some(v) = version {
        out["version"] = json!({
            "applicationId": app["ApplicationId"],
            "creationTime": "2024-05-06T07:08:09.000Z",
            "parameterDefinitions": [],
            "requiredCapabilities": [],
            "resourcesSupported": true,
            "semanticVersion": v,
            "templateUrl": format!("https://m2-sar-templates.s3.amazonaws.com/{v}/template.yaml"),
        });
    }
    out
}

/// A function or layer whose code location is not an S3 URI (SAR only accepts packaged
/// templates).
fn invalid_code_uri(template: &str) -> Option<String> {
    let doc =
        sam_template::yaml::load_template(template, sam_template::yaml::LoadMode::Cli).ok()?;
    for (lid, r) in doc.get("Resources")?.as_object()? {
        let prop = match r.get("Type").and_then(Value::as_str)? {
            "AWS::Serverless::Function" => "CodeUri",
            "AWS::Serverless::LayerVersion" => "ContentUri",
            _ => continue,
        };
        if let Some(uri) = r
            .get("Properties")
            .and_then(|p| p.get(prop))
            .and_then(Value::as_str)
        {
            if !uri.starts_with("s3://") {
                return Some(format!(
                    "Invalid S3 URI for resource {lid}, property {prop}: '{uri}'. The S3 URI must use the format s3://bucket/key."
                ));
            }
        }
    }
    None
}

pub(super) fn handle(req: &Request, state: &mut Value) -> Response {
    let path = url_decode(&req.path);
    let body = body_json(req);
    let rest = path.strip_prefix("/applications").unwrap_or("");
    let (id, version) = match rest.strip_prefix('/') {
        None => (None, None),
        Some(r) => match r.split_once("/versions/") {
            Some((id, v)) => (Some(id.to_owned()), Some(v.to_owned())),
            None => (Some(r.to_owned()), None),
        },
    };
    match (req.method.as_str(), id, version) {
        ("POST", None, None) => {
            let name = body["name"].as_str().unwrap_or("").to_owned();
            let arn = app_arn(&name);
            if let Some(app) = find(state, &arn) {
                let msg = app["ConflictMessage"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("Application with id {arn} already exists"));
                return rest_json_err(409, "ConflictException", &msg);
            }
            if let Some(msg) = body["templateBody"].as_str().and_then(invalid_code_uri) {
                return rest_json_err(400, "BadRequestException", &msg);
            }
            let mut app = json!({"ApplicationId": arn});
            for (wire, key) in META {
                if !body[*wire].is_null() {
                    app[*key] = body[*wire].clone();
                }
            }
            let v = body["semanticVersion"].as_str().map(str::to_owned);
            app["Versions"] = json!(v.iter().collect::<Vec<_>>());
            let out = app_json(&app, v.as_deref());
            apps(state).push(app);
            json_ok(201, &out)
        }
        ("PATCH", Some(id), None) => match find(state, &id) {
            Some(app) => {
                for wire in [
                    "author",
                    "description",
                    "homePageUrl",
                    "labels",
                    "readmeBody",
                    "readmeUrl",
                ] {
                    if !body[wire].is_null() {
                        let key = META.iter().find(|(w, _)| *w == wire).map(|(_, k)| *k);
                        app[key.unwrap_or(wire)] = body[wire].clone();
                    }
                }
                let last = app["Versions"]
                    .as_array()
                    .and_then(|v| v.last())
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                json_ok(200, &app_json(app, last.as_deref()))
            }
            None => not_found(&id),
        },
        ("PUT", Some(id), Some(v)) => {
            let template = body["templateBody"].as_str().map(str::to_owned);
            let Some(app) = find(state, &id) else {
                return not_found(&id);
            };
            let versions = app["Versions"].as_array().cloned().unwrap_or_default();
            if versions.iter().any(|x| x == v.as_str()) {
                return rest_json_err(
                    409,
                    "ConflictException",
                    &format!(
                        "Cannot publish version {v} for application {id} because it already exists"
                    ),
                );
            }
            if let Some(msg) = template.as_deref().and_then(invalid_code_uri) {
                return rest_json_err(400, "BadRequestException", &msg);
            }
            let mut versions = versions;
            versions.push(json!(v));
            app["Versions"] = Value::Array(versions);
            if !body["sourceCodeUrl"].is_null() {
                app["SourceCodeUrl"] = body["sourceCodeUrl"].clone();
            }
            let out = app_json(app, Some(&v))["version"].clone();
            json_ok(201, &out)
        }
        ("GET", Some(id), None) => {
            let q = parse_form(&req.query);
            let wanted = get(&q, "semanticVersion").map(str::to_owned);
            let Some(app) = find(state, &id) else {
                return not_found(&id);
            };
            let versions = app["Versions"].as_array().cloned().unwrap_or_default();
            match wanted {
                Some(v) if !versions.iter().any(|x| x == v.as_str()) => rest_json_err(
                    404,
                    "NotFoundException",
                    &format!("Application {id} with version {v} could not be found."),
                ),
                Some(v) => json_ok(200, &app_json(app, Some(&v))),
                None => {
                    let last = versions.last().and_then(Value::as_str).map(str::to_owned);
                    json_ok(200, &app_json(app, last.as_deref()))
                }
            }
        }
        _ => rest_json_err(
            400,
            "UnknownOperationException",
            &format!(
                "m2 fake: unsupported sar request {} {}",
                req.method, req.path
            ),
        ),
    }
}

fn not_found(id: &str) -> Response {
    rest_json_err(
        404,
        "NotFoundException",
        &format!("Application {id} could not be found."),
    )
}
