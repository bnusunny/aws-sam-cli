//! Local API Gateway emulation behind `sam local start-api`.
//!
//! Modules (upstream in parentheses):
//! - [`provider`]: API collection from templates (`samcli/lib/providers/api_provider.py`,
//!   `api_collector.py`, `sam_api_provider.py`, `cfn_api_provider.py`,
//!   `cfn_base_api_provider.py`, `samcli/commands/local/lib/swagger/*`, and the SAM
//!   translator's implicit-API / default-definition-body plugins the CLI runs first).
//! - [`router`]: Flask/werkzeug-style route matching (`samcli/local/apigw/path_converter.py`
//!   plus the werkzeug URL map behaviour upstream relies on).
//! - [`event`]: request -> Lambda event, v1 and v2 (`samcli/local/apigw/event_constructor.py`,
//!   `samcli/local/events/api_event.py`).
//! - [`response`]: Lambda proxy output -> HTTP response and the fixed error bodies
//!   (`local_apigw_service.py` `_parse_v*_payload_format_lambda_output`,
//!   `service_error_responses.py`).
//! - [`authorizer`]: Lambda request/token authorizers (`authorizers/lambda_authorizer.py`,
//!   `samcli/commands/local/lib/validators/*`).
//! - [`service`]: the request handler (`local_apigw_service.py` `_request_handler`) and
//!   static files.

pub mod authorizer;
pub mod event;
pub mod provider;
pub mod response;
pub mod router;
pub mod service;

use serde_json::{Map, Value};

pub use authorizer::LambdaAuthorizer;
pub use provider::collect_api;
pub use service::ApiService;

/// `Route.API`.
pub const API: &str = "Api";
/// `Route.HTTP`.
pub const HTTP: &str = "HttpApi";
/// `Route.ANY_HTTP_METHODS`.
pub const ANY_HTTP_METHODS: [&str; 7] =
    ["GET", "DELETE", "PUT", "POST", "HEAD", "OPTIONS", "PATCH"];

pub const CORS_ORIGIN_HEADER: &str = "Access-Control-Allow-Origin";
pub const CORS_METHODS_HEADER: &str = "Access-Control-Allow-Methods";
pub const CORS_HEADERS_HEADER: &str = "Access-Control-Allow-Headers";
pub const CORS_CREDENTIALS_HEADER: &str = "Access-Control-Allow-Credentials";
pub const CORS_MAX_AGE_HEADER: &str = "Access-Control-Max-Age";

/// `provider.Cors`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Cors {
    pub allow_origin: Option<String>,
    pub allow_methods: Option<String>,
    pub allow_headers: Option<String>,
    pub allow_credentials: Option<String>,
    /// A string for REST APIs, an int for HTTP APIs (sent with Python `str()`).
    pub max_age: Option<Value>,
}

impl Cors {
    /// `Cors.cors_to_headers`.
    pub fn to_headers(
        cors: Option<&Cors>,
        request_origin: Option<&str>,
        event_type: &str,
    ) -> Vec<(String, String)> {
        let Some(cors) = cors else {
            return Vec::new();
        };
        let origin = if event_type == API {
            cors.allow_origin.clone()
        } else {
            let Some(req) = request_origin.filter(|o| !o.is_empty()) else {
                return Vec::new();
            };
            let allowed: Vec<String> = cors
                .allow_origin
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| s.split(',').map(|o| o.trim().to_string()).collect())
                .unwrap_or_default();
            if allowed.iter().any(|o| o == "*") {
                Some("*".to_string())
            } else if allowed.iter().any(|o| o == req) {
                Some(req.to_string())
            } else {
                return Vec::new();
            }
        };
        let mut out = Vec::new();
        let mut push = |k: &str, v: Option<String>| {
            if let Some(v) = v {
                out.push((k.to_string(), v));
            }
        };
        push(CORS_ORIGIN_HEADER, origin);
        push(CORS_METHODS_HEADER, cors.allow_methods.clone());
        push(CORS_HEADERS_HEADER, cors.allow_headers.clone());
        push(CORS_CREDENTIALS_HEADER, cors.allow_credentials.clone());
        push(CORS_MAX_AGE_HEADER, cors.max_age.as_ref().map(py_str));
        out
    }
}

/// `samcli.local.apigw.route.Route`.
#[derive(Debug, Clone, PartialEq)]
pub struct Route {
    pub function_name: Option<String>,
    pub path: String,
    pub methods: Vec<String>,
    pub event_type: String,
    pub payload_format_version: Option<String>,
    pub is_default_route: bool,
    pub operation_name: Option<String>,
    pub stack_path: String,
    pub authorizer_name: Option<String>,
    pub authorizer: Option<LambdaAuthorizer>,
    pub use_default_authorizer: bool,
    pub cors: Option<Cors>,
}

impl Route {
    pub fn new(function_name: Option<String>, path: &str, methods: &[String]) -> Self {
        Route {
            function_name,
            path: path.to_string(),
            methods: normalize_methods(methods),
            event_type: API.to_string(),
            payload_format_version: None,
            is_default_route: false,
            operation_name: None,
            stack_path: String::new(),
            authorizer_name: None,
            authorizer: None,
            use_default_authorizer: true,
            cors: None,
        }
    }
}

/// `Route.normalize_method`: upper-case; `ANY` becomes every method.
pub fn normalize_methods(methods: &[String]) -> Vec<String> {
    let up: Vec<String> = methods.iter().map(|m| m.to_uppercase()).collect();
    if up.iter().any(|m| m == "ANY") {
        return ANY_HTTP_METHODS.iter().map(|s| s.to_string()).collect();
    }
    up
}

/// `provider.Api`.
#[derive(Debug, Clone, Default)]
pub struct Api {
    pub routes: Vec<Route>,
    pub cors: Option<Cors>,
    pub binary_media_types: Vec<String>,
    pub stage_name: Option<String>,
    pub stage_variables: Option<Map<String, Value>>,
}

/// Python `str()` of a JSON value (`str` itself for strings, `repr` otherwise).
pub fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => crate::py_repr(other),
    }
}

/// Python truthiness of a JSON value.
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}
