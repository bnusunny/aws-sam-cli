//! JSON-RPC protocol 0.3. Upstream server: `aws_lambda_builders/__main__.py`; upstream client:
//! SAM CLI `samcli/local/docker/lambda_build_container.py` (`_make_request`, response mapping).
//!
//! The same types serve both sides: [`handle_request`] is the server (`lambda-builders` bin), and
//! [`BuildRequest`] + [`parse_response`] + [`invoke`] are the client SAM uses to talk to the Python
//! builders inside `public.ecr.aws/sam/build-*` images.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::workflow::{BuildParams, Capability};
use crate::{LambdaBuilder, LambdaBuilderError, RPC_PROTOCOL_VERSION};

pub const METHOD_BUILD: &str = "LambdaBuilder.build";
pub const CODE_METHOD_UNAVAILABLE: i64 = -32601;
pub const CODE_WORKFLOW_ERROR: i64 = 400;
pub const CODE_INTERNAL_ERROR: i64 = 500;
pub const CODE_UNSUPPORTED_PROTOCOL: i64 = 505;

/// `params` of a `LambdaBuilder.build` request, field-for-field as SAM CLI sends them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BuildRequestParams {
    #[serde(rename = "__protocol_version")]
    pub protocol_version: String,
    pub capability: Capability,
    pub source_dir: String,
    pub artifacts_dir: String,
    pub scratch_dir: String,
    pub manifest_path: String,
    pub runtime: Option<String>,
    pub optimizations: Option<Value>,
    pub options: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable_search_paths: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_dependencies: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dependencies_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub combine_dependencies: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub architecture: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_building_layer: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experimental_flags: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_in_source: Option<bool>,
    /// Upstream accepts module names to import; this port has a static registry and ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supported_workflows: Option<Value>,
}

impl BuildRequestParams {
    /// Wire params from library params (the client side).
    pub fn from_build_params(capability: Capability, p: &BuildParams) -> Self {
        let s = |p: &PathBuf| p.to_string_lossy().into_owned();
        Self {
            protocol_version: RPC_PROTOCOL_VERSION.into(),
            capability,
            source_dir: s(&p.source_dir),
            artifacts_dir: s(&p.artifacts_dir),
            scratch_dir: s(&p.scratch_dir),
            manifest_path: s(&p.manifest_path),
            runtime: p.runtime.clone(),
            optimizations: p.optimizations.clone(),
            options: p.options.clone().map(Value::Object),
            executable_search_paths: p
                .executable_search_paths
                .as_ref()
                .map(|v| v.iter().map(s).collect()),
            mode: p.mode.clone(),
            download_dependencies: Some(p.download_dependencies),
            dependencies_dir: p.dependencies_dir.as_ref().map(s),
            combine_dependencies: Some(p.combine_dependencies),
            architecture: Some(p.architecture.clone()),
            is_building_layer: Some(p.is_building_layer),
            experimental_flags: Some(p.experimental_flags.clone()),
            build_in_source: p.build_in_source,
            supported_workflows: None,
        }
    }

    /// Library params from wire params (the server side), applying upstream's `.get(..., default)`s.
    pub fn to_build_params(&self) -> BuildParams {
        let mut p = BuildParams::new(
            &self.source_dir,
            &self.artifacts_dir,
            &self.scratch_dir,
            &self.manifest_path,
        );
        p.runtime = self.runtime.clone();
        p.optimizations = self.optimizations.clone();
        p.options = match &self.options {
            Some(Value::Object(m)) => Some(m.clone()),
            _ => None,
        };
        p.executable_search_paths = self
            .executable_search_paths
            .as_ref()
            .map(|v| v.iter().map(PathBuf::from).collect());
        p.mode = self.mode.clone();
        p.download_dependencies = self.download_dependencies.unwrap_or(true);
        p.dependencies_dir = self.dependencies_dir.as_ref().map(PathBuf::from);
        p.combine_dependencies = self.combine_dependencies.unwrap_or(true);
        if let Some(a) = &self.architecture {
            p.architecture = a.clone();
        }
        p.is_building_layer = self.is_building_layer.unwrap_or(false);
        p.experimental_flags = self.experimental_flags.clone().unwrap_or_default();
        p.build_in_source = self.build_in_source;
        p
    }
}

/// A whole request. SAM CLI sends `"jsonschema": "2.0"` (sic) instead of `"jsonrpc"`; both are kept.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BuildRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jsonrpc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jsonschema: Option<String>,
    pub id: Value,
    pub method: String,
    pub params: BuildRequestParams,
}

impl BuildRequest {
    /// The request exactly as SAM CLI 1.174.1 shapes it (`"jsonschema": "2.0"`, `"id": 1`).
    pub fn sam_cli(params: BuildRequestParams) -> Self {
        Self {
            jsonrpc: None,
            jsonschema: Some("2.0".into()),
            id: json!(1),
            method: METHOD_BUILD.into(),
            params,
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("request serialises")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BuildResult {
    pub artifacts_dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Response {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<BuildResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

fn success(id: Value, artifacts_dir: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "result": {"artifacts_dir": artifacts_dir}}).to_string()
}

fn error(id: Value, code: i64, message: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}).to_string()
}

/// Upstream `_parse_version`: `^([0-9])+.([0-9]+)$` (note the unescaped `.`), then `float()`.
fn parse_version(v: &str) -> Option<f64> {
    let re = regex::Regex::new(r"^([0-9])+.([0-9]+)$").expect("static regex");
    if !re.is_match(v) {
        return None;
    }
    v.parse::<f64>().ok()
}

/// Server side: handle one request string, returning `(response_json, exit_code)`.
pub fn handle_request(request: &str) -> (String, i32) {
    let raw: Value = match serde_json::from_str(request) {
        Ok(v) => v,
        Err(e) => return (error(Value::Null, CODE_INTERNAL_ERROR, &e.to_string()), 1),
    };
    let id = raw.get("id").cloned().unwrap_or(Value::Null);
    if raw.get("method").and_then(Value::as_str) != Some(METHOD_BUILD) {
        return (error(id, CODE_METHOD_UNAVAILABLE, "Method unavailable"), 1);
    }
    let params = raw
        .get("params")
        .cloned()
        .unwrap_or(Value::Object(Map::new()));
    let version = params
        .get("__protocol_version")
        .and_then(Value::as_str)
        .and_then(parse_version);
    let current = parse_version(RPC_PROTOCOL_VERSION).expect("own version parses");
    match version {
        Some(v) if v <= current => {}
        _ => {
            return (
                error(
                    id,
                    CODE_UNSUPPORTED_PROTOCOL,
                    "Unsupported Protocol Version",
                ),
                1,
            )
        }
    }
    let params: BuildRequestParams = match serde_json::from_value(params) {
        Ok(p) => p,
        Err(e) => return (error(id, CODE_INTERNAL_ERROR, &e.to_string()), 1),
    };
    let artifacts_dir = params.artifacts_dir.clone();
    let result = LambdaBuilder::from_capability(params.capability.clone())
        .and_then(|b| b.build(params.to_build_params()));
    match result {
        Ok(()) => (success(id, &artifacts_dir), 0),
        Err(e) if e.is_workflow_error() => (error(id, CODE_WORKFLOW_ERROR, &e.to_string()), 1),
        Err(e) => (error(id, CODE_INTERNAL_ERROR, &e.to_string()), 1),
    }
}

/// Client-side classification of a failed build, as SAM CLI maps it.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ClientError {
    /// 4xx: `BuildInsideContainerError`.
    #[error("{0}")]
    Build(String),
    /// 505 / -32601: `UnsupportedBuilderLibraryVersionError`.
    #[error("{0}")]
    UnsupportedVersion(String),
    /// Anything else, including an unparsable response.
    #[error("{0}")]
    Other(String),
}

/// Parse a response line into the built artifacts dir or a [`ClientError`].
pub fn parse_response(stdout: &str) -> Result<BuildResult, ClientError> {
    let resp: Response = serde_json::from_str(stdout.trim()).map_err(|e| {
        ClientError::Other(format!(
            "Builder returned an invalid response: {e}: {stdout}"
        ))
    })?;
    if let Some(err) = resp.error {
        return Err(match err.code {
            CODE_UNSUPPORTED_PROTOCOL | CODE_METHOD_UNAVAILABLE => {
                ClientError::UnsupportedVersion(err.message)
            }
            400..=499 => ClientError::Build(err.message),
            _ => ClientError::Other(err.message),
        });
    }
    resp.result
        .ok_or_else(|| ClientError::Other("Builder response has neither result nor error".into()))
}

/// Run a `lambda-builders`-speaking command with the request on stdin and parse its answer.
/// For container builds the caller supplies e.g. a `docker exec` command; logs (stderr) pass through.
pub fn invoke(mut command: Command, request: &BuildRequest) -> Result<BuildResult, ClientError> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| ClientError::Other(e.to_string()))?;
    child
        .stdin
        .take()
        .expect("piped")
        .write_all(request.to_json().as_bytes())
        .map_err(|e| ClientError::Other(e.to_string()))?;
    let out = child
        .wait_with_output()
        .map_err(|e| ClientError::Other(e.to_string()))?;
    parse_response(&String::from_utf8_lossy(&out.stdout))
}

impl From<LambdaBuilderError> for ClientError {
    fn from(e: LambdaBuilderError) -> Self {
        ClientError::Other(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Contract cases from upstream tests/functional/test_cli.py.

    #[test]
    fn unknown_method_is_32601() {
        let (resp, code) =
            handle_request(r#"{"jsonrpc":"2.0","id":7,"method":"Foo.bar","params":{}}"#);
        assert_eq!(code, 1);
        let r: Response = serde_json::from_str(&resp).unwrap();
        assert_eq!(r.id, json!(7));
        assert_eq!(
            r.error.unwrap(),
            RpcError {
                code: -32601,
                message: "Method unavailable".into()
            }
        );
    }

    #[test]
    fn protocol_version_checks() {
        for v in ["0.4", "1.0", "abc", "0.33.1"] {
            let req = format!(
                r#"{{"id":1,"method":"LambdaBuilder.build","params":{{"__protocol_version":"{v}"}}}}"#
            );
            let (resp, code) = handle_request(&req);
            assert_eq!(code, 1);
            assert_eq!(
                parse_response(&resp),
                Err(ClientError::UnsupportedVersion(
                    "Unsupported Protocol Version".into()
                )),
                "{v}"
            );
        }
        // "0.2" and "0.3" pass the version gate and fail later (unknown workflow -> 400).
        for v in ["0.2", "0.3"] {
            let req = format!(
                r#"{{"id":1,"method":"LambdaBuilder.build","params":{{"__protocol_version":"{v}",
                "capability":{{"language":"cobol","dependency_manager":null,"application_framework":null}},
                "source_dir":"/s","artifacts_dir":"/a","scratch_dir":"/t","manifest_path":"/m",
                "runtime":null,"optimizations":null,"options":null}}}}"#
            );
            let (resp, _) = handle_request(&req);
            assert_eq!(
                parse_response(&resp),
                Err(ClientError::Build(
                    "Unable to find a workflow matching given capability: cobol, None, None".into()
                ))
            );
        }
    }

    #[test]
    fn sam_cli_request_shape_round_trips() {
        let mut p = BuildParams::new(
            "/tmp/samcli/source",
            "/tmp/samcli/artifacts",
            "/tmp/samcli/scratch",
            "/tmp/samcli/source/requirements.txt",
        );
        p.runtime = Some("python3.12".into());
        let req = BuildRequest::sam_cli(BuildRequestParams::from_build_params(
            Capability::new("python", Some("pip"), None),
            &p,
        ));
        let v: Value = serde_json::from_str(&req.to_json()).unwrap();
        assert_eq!(v["jsonschema"], "2.0");
        assert_eq!(v["params"]["__protocol_version"], "0.3");
        assert_eq!(
            v["params"]["capability"]["application_framework"],
            Value::Null
        );
        let back: BuildRequest = serde_json::from_value(v).unwrap();
        let bp = back.params.to_build_params();
        assert_eq!(bp.runtime.as_deref(), Some("python3.12"));
        assert!(bp.download_dependencies && bp.combine_dependencies);
        assert_eq!(bp.architecture, "x86_64");
    }

    #[test]
    fn response_mapping() {
        assert_eq!(
            parse_response(r#"{"jsonrpc":"2.0","id":1,"result":{"artifacts_dir":"/a"}}"#)
                .unwrap()
                .artifacts_dir,
            "/a"
        );
        assert!(matches!(
            parse_response(r#"{"jsonrpc":"2.0","id":1,"error":{"code":500,"message":"x"}}"#),
            Err(ClientError::Other(_))
        ));
    }
}
