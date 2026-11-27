//! The local Lambda Invoke API behind `sam local start-lambda`.
//!
//! Ports `samcli/local/lambda_service/local_lambda_http_service.py` (routes, request
//! validation, the invoke handler), `lambda_error_responses.py` (every error body and header,
//! byte for byte), `LambdaOutputParser` from `samcli/local/services/base_local_service.py`
//! and `samcli/lib/utils/name_utils.py` (function name / ARN normalization).
//!
//! Requests are served by [`crate::http_server`] (loopback only). Invokes share one
//! [`LocalLambdaRunner`] and run one at a time.
//!
//! shortcut: upstream serves concurrent invokes from Flask threads (and per-container
//! concurrency in warm mode); here they queue on the runner. Durable functions: a durable
//! `Invoke` runs through the emulator ([`crate::durable::invoke`]) and answers with the
//! `X-Amz-Durable-Execution-Arn` header; the `/2025-12-01/...` endpoints call the emulator in
//! a `DurableContext` each, as upstream's handlers do.

use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::task::JoinHandle;

use crate::http_server::{self, Request, Response};
use crate::invoke::{LocalLambdaRunner, EVENT, REQUEST_RESPONSE};
use crate::LocalError;

/// `LambdaErrorResponses` error tuples: `(x-amzn-errortype, status)`.
pub const UNSUPPORTED_MEDIA_TYPE: (&str, u16) = ("UnsupportedMediaType", 415);
pub const SERVICE: (&str, u16) = ("Service", 500);
pub const RESOURCE_NOT_FOUND: (&str, u16) = ("ResourceNotFound", 404);
pub const INVALID_REQUEST_CONTENT: (&str, u16) = ("InvalidRequestContent", 400);
pub const VALIDATION: (&str, u16) = ("ValidationException", 400);
pub const NOT_IMPLEMENTED: (&str, u16) = ("NotImplemented", 501);
pub const CONTAINER_CREATION_FAILED: (&str, u16) = ("ContainerCreationFailed", 501);
pub const PATH_NOT_FOUND: (&str, u16) = ("PathNotFoundLocally", 404);
pub const METHOD_NOT_ALLOWED: (&str, u16) = ("MethodNotAllowedLocally", 405);

const USER_ERROR: &str = "User";
const SERVICE_ERROR: &str = "Service";
const LOCAL_SERVICE_ERROR: &str = "LocalService";

/// `LAMBDA_FUNCTION_NAME_PATTERN` (quoted in validation messages).
pub const LAMBDA_FUNCTION_NAME_PATTERN: &str =
    r"^(arn:[^:]+:lambda:[^:]*:\d{12}:function:|\d{12}:function:)?[a-zA-Z0-9-_\.\[\]]+(:[\w$-]+)?$";

/// `LambdaErrorResponses` constructors.
pub mod errors {
    use super::*;

    /// `_construct_error_response_body` + `_construct_headers` + `service_response`.
    fn error(kind: (&str, u16), error_type: &str, message: &str) -> Response {
        // json.dumps(OrderedDict([("Type", ...), ("Message", ...)])), ASCII-escaped.
        let body = format!(
            "{{\"Type\": {}, \"Message\": {}}}",
            py_json_str(error_type),
            py_json_str(message)
        );
        Response::new(kind.1, body)
            .with_header("x-amzn-errortype", kind.0)
            .with_header("Content-Type", "application/json")
    }

    pub fn resource_not_found(function_name: &str) -> Response {
        error(
            RESOURCE_NOT_FOUND,
            USER_ERROR,
            &format!(
                "Function not found: arn:aws:lambda:us-west-2:012345678901:function:{function_name}"
            ),
        )
    }
    pub fn invalid_request_content(message: &str) -> Response {
        error(INVALID_REQUEST_CONTENT, USER_ERROR, message)
    }
    pub fn validation_exception(message: &str) -> Response {
        error(VALIDATION, USER_ERROR, message)
    }
    pub fn unsupported_media_type(content_type: &str) -> Response {
        error(
            UNSUPPORTED_MEDIA_TYPE,
            USER_ERROR,
            &format!("Unsupported content type: {content_type}"),
        )
    }
    pub fn generic_service_exception() -> Response {
        error(SERVICE, SERVICE_ERROR, "ServiceException")
    }
    pub fn not_implemented_locally(message: &str) -> Response {
        error(NOT_IMPLEMENTED, LOCAL_SERVICE_ERROR, message)
    }
    pub fn generic_path_not_found() -> Response {
        error(PATH_NOT_FOUND, LOCAL_SERVICE_ERROR, "PathNotFoundException")
    }
    pub fn generic_method_not_allowed() -> Response {
        error(
            METHOD_NOT_ALLOWED,
            LOCAL_SERVICE_ERROR,
            "MethodNotAllowedException",
        )
    }
    pub fn container_creation_failed(message: &str) -> Response {
        error(CONTAINER_CREATION_FAILED, LOCAL_SERVICE_ERROR, message)
    }
    pub fn durable_execution_not_found(execution_arn: &str) -> Response {
        error(
            RESOURCE_NOT_FOUND,
            USER_ERROR,
            &format!("Durable execution not found: {execution_arn}"),
        )
    }
}

/// Python `json.dumps(str)` (ensure_ascii).
fn py_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                let mut buf = [0u16; 2];
                for u in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{u:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `InvalidFunctionNameException`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidFunctionName(pub String);

fn invalid_name(id: &str) -> InvalidFunctionName {
    InvalidFunctionName(format!(
        "1 validation error detected: Value '{id}' at 'functionName' failed to satisfy constraint: Member must satisfy regular expression pattern: {LAMBDA_FUNCTION_NAME_PATTERN}"
    ))
}

/// `normalize_sam_function_identifier`: `Stack/arn:...:function:Fn:alias` -> `Stack/Fn`.
pub fn normalize_sam_function_identifier(id: &str) -> Result<String, InvalidFunctionName> {
    match id.rsplit_once('/') {
        Some((stack, f)) => Ok(format!("{stack}/{}", normalize_lambda_function_name(f)?)),
        None => normalize_lambda_function_name(id),
    }
}

/// `normalize_lambda_function_name`.
pub fn normalize_lambda_function_name(id: &str) -> Result<String, InvalidFunctionName> {
    if id.starts_with("arn:") {
        // ARNParts.
        let re = regex::Regex::new(
            r"^arn:([a-zA-Z0-9_-]+):([a-zA-Z0-9_-]+):([a-zA-Z0-9_-]*):([a-zA-Z0-9_-]*)(?::([a-zA-Z0-9_-]+))?(?::(.+))",
        )
        .expect("static regex");
        let Some(m) = re.captures(id) else {
            if id.split(':').count() < 5 {
                return Err(invalid_name(id));
            }
            return Ok(id.to_owned());
        };
        let service = m.get(2).map_or("", |g| g.as_str());
        let tail = m.get(6).map_or("", |g| g.as_str());
        let (resource_type, resource_id) = match m.get(5) {
            Some(t) => (t.as_str(), tail),
            None => match tail.split_once('/') {
                Some((t, r)) => (t, r),
                None => ("", tail),
            },
        };
        if service == "lambda" && resource_type == "function" {
            let name = resource_id.split(':').next().unwrap_or("");
            return Ok(if name.is_empty() { id } else { name }.to_owned());
        } else if service != "lambda" {
            return Err(invalid_name(id));
        }
        // A Lambda ARN of another resource type falls through to the pattern check.
    } else if id.split(':').count() >= 3 {
        let parts: Vec<&str> = id.split(':').collect();
        if parts[1] == "function" && !parts[2].is_empty() {
            return Ok(parts[2].to_owned());
        } else if parts[1] == "function" {
            return Err(invalid_name(id));
        }
        return Ok(id.to_owned());
    } else if id.contains(':') {
        let parts: Vec<&str> = id.split(':').collect();
        if parts.len() == 2
            && parts[1] != "function"
            && !parts[0].is_empty()
            && !parts[1].is_empty()
        {
            return Ok(parts[0].to_owned());
        }
    }
    // Python's `re.match` with `$` also matches before a trailing newline.
    let re = regex::Regex::new(LAMBDA_FUNCTION_NAME_PATTERN).expect("static regex");
    let trimmed = id.strip_suffix('\n').unwrap_or(id);
    if !re.is_match(trimmed) || trimmed.contains('\n') {
        return Err(invalid_name(id));
    }
    Ok(id.to_owned())
}

/// `LambdaOutputParser.is_lambda_error_response`: the output looks like a Lambda error
/// (`errorMessage` + `errorType`, and only error keys or exactly three keys).
pub fn is_lambda_error_response(output: &[u8]) -> bool {
    let Ok(Value::Object(m)) = serde_json::from_slice::<Value>(output) else {
        return false;
    };
    const ALL: [&str; 4] = ["errorMessage", "errorType", "stackTrace", "cause"];
    m.contains_key("errorMessage")
        && m.contains_key("errorType")
        && (m.keys().all(|k| ALL.contains(&k.as_str())) || m.len() == 3)
}

/// werkzeug's URL decoding of the path before routing (UTF-8, invalid bytes replaced).
fn decode_path(raw: &str) -> String {
    let b = raw.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The Flask URL map of `LocalLambdaHttpService.create`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// `POST /2015-03-31/functions/<function_path>/invocations`.
    Invoke(String),
    /// `GET /2025-12-01/durable-executions/<arn>` (and its `/history`), `POST .../stop`,
    /// `POST /2025-12-01/durable-execution-callbacks/<id>/{succeed,fail,heartbeat}`.
    Durable(&'static str, String),
    /// werkzeug's automatic `OPTIONS` answer for a durable rule (`Allow` lists the methods).
    Options(Vec<&'static str>),
    MethodNotAllowed,
    NotFound,
}

/// werkzeug `PathConverter` (`[^/].*?`): non-empty, not starting with `/`.
fn path_arg(s: &str) -> Option<String> {
    (!s.is_empty() && !s.starts_with('/')).then(|| s.to_owned())
}

/// Match `method path` (path still percent-encoded) against the URL map.
pub fn route(method: &str, raw_path: &str) -> Route {
    let path = decode_path(raw_path);
    // (methods, automatic OPTIONS, endpoint, argument)
    let mut matches: Vec<(&[&str], bool, &'static str, String)> = Vec::new();
    if let Some(name) = path
        .strip_prefix("/2015-03-31/functions/")
        .and_then(|r| r.strip_suffix("/invocations"))
        .filter(|n| !n.is_empty())
    {
        matches.push((&["POST"], false, "invoke", name.to_owned()));
    }
    if let Some(rest) = path.strip_prefix("/2025-12-01/durable-executions/") {
        if let Some(a) = rest.strip_suffix("/history").and_then(path_arg) {
            matches.push((&["GET", "HEAD"], true, "get_durable_execution_history", a));
        }
        if let Some(a) = rest.strip_suffix("/stop").and_then(path_arg) {
            matches.push((&["POST"], true, "stop_durable_execution", a));
        }
        if let Some(a) = path_arg(rest) {
            matches.push((&["GET", "HEAD"], true, "get_durable_execution", a));
        }
    }
    if let Some(rest) = path.strip_prefix("/2025-12-01/durable-execution-callbacks/") {
        for (suffix, ep) in [
            ("/succeed", "send_callback_success"),
            ("/fail", "send_callback_failure"),
            ("/heartbeat", "send_callback_heartbeat"),
        ] {
            if let Some(a) = rest.strip_suffix(suffix).and_then(path_arg) {
                matches.push((&["POST"], true, ep, a));
            }
        }
    }
    if matches.is_empty() {
        return Route::NotFound;
    }
    for (methods, _, ep, arg) in &matches {
        if methods.contains(&method) {
            return if *ep == "invoke" {
                Route::Invoke(arg.clone())
            } else {
                Route::Durable(ep, arg.clone())
            };
        }
    }
    if method == "OPTIONS" && matches.iter().any(|m| m.1) {
        let mut allow: Vec<&'static str> = vec!["OPTIONS"];
        for (methods, auto, _, _) in &matches {
            if *auto {
                allow.extend(methods.iter().copied());
            }
        }
        allow.sort_unstable();
        allow.dedup();
        return Route::Options(allow);
    }
    Route::MethodNotAllowed
}

/// `LocalLambdaHttpService`: the request handler over a shared runner.
pub struct LambdaService {
    runner: Arc<tokio::sync::Mutex<LocalLambdaRunner>>,
    /// `FUNCTION_LOGICAL_IDS`: only these functions are served (empty: all).
    functions: Vec<String>,
    /// Event invokes still running (upstream's executor threads are joined at exit).
    pending: Mutex<Vec<JoinHandle<()>>>,
}

/// What the invoke handler decided beyond the response: an `Event` invoke to start once
/// the request is logged.
type Deferred = Option<(crate::providers::Function, String, Option<String>)>;

impl LambdaService {
    /// Wrap `runner`; it stops aborting invokes on SIGINT (the server owns the signals).
    pub fn new(mut runner: LocalLambdaRunner, functions: Vec<String>) -> Arc<Self> {
        runner.set_signal_abort(false);
        runner.set_service_context();
        Arc::new(LambdaService {
            runner: Arc::new(tokio::sync::Mutex::new(runner)),
            functions,
            pending: Mutex::new(Vec::new()),
        })
    }

    /// Serve one request: route, validate, invoke, then log werkzeug's request line.
    pub async fn handle(self: Arc<Self>, req: Request) -> Response {
        let (resp, deferred) = self.respond(&req).await;
        http_server::log_stderr(&http_server::request_log_line(&req, resp.status));
        if let Some((f, event, tenant)) = deferred {
            let runner = self.runner.clone();
            let name = f.name.clone();
            let h = tokio::spawn(async move {
                let mut r = runner.lock().await;
                r.set_tenant_id(tenant);
                if let Err(e) = r.invoke_found(f, &event, EVENT).await {
                    tracing::error!("Async invocation failed for function {name}: {e}");
                }
            });
            if let Ok(mut p) = self.pending.lock() {
                p.retain(|h| !h.is_finished());
                p.push(h);
            }
        }
        resp
    }

    async fn respond(&self, req: &Request) -> (Response, Deferred) {
        match route(&req.method, &req.path) {
            Route::NotFound => (errors::generic_path_not_found(), None),
            Route::MethodNotAllowed => (errors::generic_method_not_allowed(), None),
            Route::Options(allow) => (
                Response::new(200, Vec::new())
                    .with_header("Content-Type", "text/html; charset=utf-8")
                    .with_header("Allow", allow.join(", ")),
                None,
            ),
            Route::Durable(endpoint, arg) => (durable_endpoint(req, endpoint, &arg).await, None),
            Route::Invoke(name) => match validate_invoke(req) {
                Err(resp) => (resp, None),
                Ok(event) => self.invoke(req, &name, event).await,
            },
        }
    }

    /// `_invoke_request_handler`.
    async fn invoke(&self, req: &Request, name: &str, event: String) -> (Response, Deferred) {
        let invocation_type = req
            .header("X-Amz-Invocation-Type")
            .unwrap_or(REQUEST_RESPONSE)
            .to_owned();
        let tenant = req.header("X-Amz-Tenant-Id").map(str::to_owned);
        let normalized = match normalize_sam_function_identifier(name) {
            Ok(n) => n,
            Err(InvalidFunctionName(m)) => {
                tracing::error!("Validation error: {m}");
                return (errors::validation_exception(&m), None);
            }
        };
        let mut runner = self.runner.lock().await;
        runner.set_tenant_id(tenant.clone());
        runner.set_durable_execution_name(
            req.header("X-Amz-Durable-Execution-Name")
                .map(str::to_owned),
        );
        let found = if let Err(e) = runner.refresh() {
            Err(e)
        } else if self.functions.is_empty() || self.serves(&runner, &normalized) {
            runner.get_function_as(&normalized, name)
        } else {
            Err(LocalError::FunctionNotFound(normalized.clone()))
        };
        let f = match found {
            Ok(f) => f,
            Err(LocalError::FunctionNotFound(_)) => {
                tracing::debug!("{normalized} was not found to invoke.");
                return (errors::resource_not_found(&normalized), None);
            }
            Err(LocalError::User(m)) if m.starts_with("Inline code is not supported") => {
                return (
                    errors::not_implemented_locally(
                        "Inline code is not supported for sam local commands. Please write your code in a separate file.",
                    ),
                    None,
                )
            }
            Err(LocalError::User(m))
                if m.starts_with("ImageUri not provided") || m.contains("tenancy configuration") =>
            {
                tracing::error!("Validation error: {m}");
                return (errors::validation_exception(&m), None);
            }
            Err(e) => {
                tracing::error!("Exception on {} [{}]: {e}", req.path, req.method);
                return (errors::generic_service_exception(), None);
            }
        };
        let durable = f.durable_config.is_some();
        // Non-durable `Event` invokes run fully async; a durable one starts its execution
        // first (its ARN is in the 202).
        if invocation_type == EVENT && !durable {
            drop(runner);
            return (Response::json(202, Vec::new()), Some((f, event, tenant)));
        }
        match runner.invoke_found(f, &event, &invocation_type).await {
            Ok(out) => {
                let arn = |r: Response| match &out.durable_execution_arn {
                    Some(a) => r.with_header(crate::durable::invoke::EXECUTION_ARN_HEADER, a),
                    None => r,
                };
                if durable && invocation_type == EVENT {
                    return (arn(Response::json(202, Vec::new())), None);
                }
                let mut resp = arn(Response::json(200, out.stdout.clone()));
                if is_lambda_error_response(&out.stdout) {
                    resp = resp.with_header("x-amz-function-error", "Unhandled");
                }
                (resp, None)
            }
            Err(LocalError::UnsupportedInvocationType(m)) => {
                tracing::warn!(
                    "invocation-type: {invocation_type} is not supported. Only Event and RequestResponse are supported."
                );
                (errors::not_implemented_locally(&m), None)
            }
            Err(LocalError::Docker(m)) => (errors::container_creation_failed(&m), None),
            Err(e) => {
                tracing::error!("Exception on {} [{}]: {e}", req.path, req.method);
                (errors::generic_service_exception(), None)
            }
        }
    }

    /// The function is one of `FUNCTION_LOGICAL_IDS` (by logical id, name or FunctionName).
    fn serves(&self, runner: &LocalLambdaRunner, id: &str) -> bool {
        runner.provider().get(id).is_some_and(|f| {
            self.functions
                .iter()
                .any(|w| *w == f.name || *w == f.function_id || f.functionname == *w)
        })
    }

    /// Wait for the `Event` invokes still running, then stop the warm containers
    /// (`InvokeContext.__exit__`). Waits for an invoke in flight to finish first.
    pub async fn shutdown(&self) {
        let pending: Vec<JoinHandle<()>> = self
            .pending
            .lock()
            .map(|mut p| std::mem::take(&mut *p))
            .unwrap_or_default();
        for h in pending {
            let _ = h.await;
        }
        self.runner.lock().await.shutdown().await;
    }
}

/// Flask's `request.get_json(silent=True) or {}`: the body as a JSON object when the
/// request says it is JSON, else empty.
fn json_body(req: &Request) -> serde_json::Map<String, Value> {
    let is_json = req.header("Content-Type").is_some_and(|c| {
        let m = c
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        m == "application/json" || (m.starts_with("application/") && m.ends_with("+json"))
    });
    match is_json.then(|| serde_json::from_slice::<Value>(&req.body).ok()) {
        Some(Some(Value::Object(m))) => m,
        _ => serde_json::Map::new(),
    }
}

/// A durable endpoint's 200: the parsed response (upstream's client pops `ResponseMetadata`),
/// dumped with `DateTimeEncoder` (timestamps as epoch floats).
fn durable_ok(shape: Option<&str>, v: Value) -> Response {
    let v = match shape {
        Some(name) => crate::durable::shapes::timestamps_as_epoch(
            name,
            &crate::durable::shapes::parse(name, &v),
        ),
        None => v,
    };
    let m = match v {
        Value::Object(m) => m,
        _ => serde_json::Map::new(),
    };
    let body = sam_template::pyjson::dumps(&Value::Object(m), &Default::default());
    Response::json(200, body)
}

/// The `/2025-12-01/...` handlers: each runs its call in a `DurableContext` (the emulator is
/// started, or attached to, for the request).
async fn durable_endpoint(req: &Request, endpoint: &str, arg: &str) -> Response {
    use crate::durable::client::{DurableError, Request as Call};
    use crate::durable::with_durable_context;
    // The executions' handlers `unquote` the (already decoded) path argument once more.
    let arn = decode_path(arg);
    let body = json_body(req);
    let text = |k: &str| body.get(k).and_then(Value::as_str).map(str::to_owned);
    // Flask's handler for an exception a view does not catch.
    let uncaught = || {
        tracing::error!("Exception on {} [{}]", decode_path(&req.path), req.method);
        errors::generic_service_exception()
    };
    match endpoint {
        "get_durable_execution" | "get_durable_execution_history" => {
            tracing::debug!(
                "Calling {}: {arn}",
                if endpoint == "get_durable_execution" {
                    "GetDurableExecution"
                } else {
                    "GetDurableExecutionHistory"
                }
            );
            let (c, shape) = if endpoint == "get_durable_execution" {
                (Call::get_execution(&arn), "GetDurableExecutionResponse")
            } else {
                let include = req
                    .query
                    .as_deref()
                    .unwrap_or("")
                    .split('&')
                    .filter_map(|p| p.split_once('='))
                    .find(|(k, _)| *k == "IncludeExecutionData")
                    .is_some_and(|(_, v)| v == "true");
                (
                    Call::get_history(&arn, include),
                    "GetDurableExecutionHistoryResponse",
                )
            };
            // A `ResourceNotFoundException` is upstream's `DurableExecutionNotFound`.
            match with_durable_context(move |client| async move { Ok(client.call(&c).await) }).await
            {
                Ok(Ok(r)) => durable_ok(Some(shape), r),
                Ok(Err(DurableError::Client { code, .. }))
                    if code == "ResourceNotFoundException" =>
                {
                    tracing::debug!("Durable execution not found: {arn}");
                    errors::durable_execution_not_found(&arn)
                }
                _ => uncaught(),
            }
        }
        "stop_durable_execution" => {
            tracing::debug!("Calling StopDurableExecution: {arn}");
            // Upstream calls `stop_durable_execution(durable_execution_arn=..., error=...)`,
            // which the client does not accept: once the emulator is up the call always fails.
            // shortcut: this mirrors an upstream bug (1.174.1 `local_lambda_http_service.py:404`
            // vs `lambda_client.py:209`); when upstream fixes it, send `Call::stop_execution`
            // and answer with `durable_ok` like the GET endpoints.
            let r = with_durable_context(|_client| async {
                Err::<(), _>(LocalError::User(
                    "DurableFunctionsClient.stop_durable_execution() got an unexpected keyword argument 'error'".into(),
                ))
            })
            .await;
            if let Err(e) = r {
                tracing::error!("Failed to stop durable execution: {e}");
            }
            errors::generic_service_exception()
        }
        _ => {
            let (op, c) = match endpoint {
                "send_callback_success" => (
                    "success",
                    // shortcut: a non-string `Result` is sent as absent; upstream hands it to
                    // botocore, whose parameter validation then fails (also a 500).
                    Call::callback_success(arg, text("Result").as_deref()),
                ),
                "send_callback_failure" => {
                    let trace: Vec<String> = body
                        .get("StackTrace")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect();
                    (
                        "failure",
                        Call::callback_failure(
                            arg,
                            text("ErrorData").as_deref(),
                            &trace,
                            text("ErrorType").as_deref(),
                            text("ErrorMessage").as_deref(),
                        ),
                    )
                }
                _ => ("heartbeat", Call::callback_heartbeat(arg)),
            };
            tracing::debug!("Calling {}: {arg}", c.operation);
            let r =
                with_durable_context(move |client| async move { Ok(client.call(&c).await) }).await;
            let e = match r {
                Ok(Ok(r)) => return durable_ok(None, r),
                Ok(Err(e)) => e.to_string(),
                Err(e) => e.to_string(),
            };
            tracing::error!("Failed to send callback {op}: {e}");
            errors::generic_service_exception()
        }
    }
}

/// `validate_request` for the invoke endpoint: the event text, or the error response.
pub fn validate_invoke(req: &Request) -> Result<String, Response> {
    let body: &[u8] = if req.body.is_empty() {
        b"{}"
    } else {
        &req.body
    };
    let Ok(text) = std::str::from_utf8(body) else {
        // Upstream's `.decode("utf-8")` raises inside before_request: Flask's 500.
        tracing::error!(
            "Exception on {} [{}]: request body is not UTF-8",
            req.path,
            req.method
        );
        return Err(errors::generic_service_exception());
    };
    if crate::pyjson_redump::redump(body).is_none() {
        tracing::debug!("Request body was not json.");
        return Err(errors::invalid_request_content(
            "Could not parse request body into json: No JSON object could be decoded",
        ));
    }
    if req
        .query
        .as_deref()
        .is_some_and(|q| q.split('&').any(|p| !p.is_empty()))
    {
        tracing::debug!(
            "Query parameters are in the request but not supported for invoke endpoint"
        );
        return Err(errors::invalid_request_content(
            "Query Parameters are not supported",
        ));
    }
    let log_type = req.header("X-Amz-Log-Type").unwrap_or("None");
    if log_type != "None" {
        tracing::debug!("log-type: {log_type} is not supported. None is only supported.");
        return Err(errors::not_implemented_locally(&format!(
            "log-type: {log_type} is not supported. None is only supported."
        )));
    }
    Ok(text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(r: &Response) -> String {
        String::from_utf8(r.body.clone()).unwrap()
    }

    #[test]
    fn error_bodies_and_headers_match_upstream() {
        let r = errors::resource_not_found("Stack/Fn");
        assert_eq!(r.status, 404);
        assert_eq!(
            body(&r),
            r#"{"Type": "User", "Message": "Function not found: arn:aws:lambda:us-west-2:012345678901:function:Stack/Fn"}"#
        );
        assert_eq!(
            r.headers,
            vec![
                (
                    "x-amzn-errortype".to_string(),
                    "ResourceNotFound".to_string()
                ),
                ("Content-Type".to_string(), "application/json".to_string())
            ]
        );
        let cases = [
            (
                errors::invalid_request_content("m"),
                400,
                "InvalidRequestContent",
                r#"{"Type": "User", "Message": "m"}"#,
            ),
            (
                errors::validation_exception("v\\d"),
                400,
                "ValidationException",
                r#"{"Type": "User", "Message": "v\\d"}"#,
            ),
            (
                errors::unsupported_media_type("text/plain"),
                415,
                "UnsupportedMediaType",
                r#"{"Type": "User", "Message": "Unsupported content type: text/plain"}"#,
            ),
            (
                errors::generic_service_exception(),
                500,
                "Service",
                r#"{"Type": "Service", "Message": "ServiceException"}"#,
            ),
            (
                errors::not_implemented_locally("é"),
                501,
                "NotImplemented",
                r#"{"Type": "LocalService", "Message": "\u00e9"}"#,
            ),
            (
                errors::generic_path_not_found(),
                404,
                "PathNotFoundLocally",
                r#"{"Type": "LocalService", "Message": "PathNotFoundException"}"#,
            ),
            (
                errors::generic_method_not_allowed(),
                405,
                "MethodNotAllowedLocally",
                r#"{"Type": "LocalService", "Message": "MethodNotAllowedException"}"#,
            ),
            (
                errors::container_creation_failed("c"),
                501,
                "ContainerCreationFailed",
                r#"{"Type": "LocalService", "Message": "c"}"#,
            ),
            (
                errors::durable_execution_not_found("arn:x"),
                404,
                "ResourceNotFound",
                r#"{"Type": "User", "Message": "Durable execution not found: arn:x"}"#,
            ),
        ];
        for (r, status, kind, b) in cases {
            assert_eq!(r.status, status);
            assert_eq!(r.headers[0].1, kind);
            assert_eq!(body(&r), b);
        }
    }

    #[test]
    fn names_normalize_like_upstream() {
        let ok = |s: &str| normalize_sam_function_identifier(s).unwrap();
        assert_eq!(ok("Fn"), "Fn");
        assert_eq!(ok("Fn:live"), "Fn");
        assert_eq!(ok("Stack/Fn:live"), "Stack/Fn");
        assert_eq!(
            ok("arn:aws:lambda:us-east-1:123456789012:function:Fn"),
            "Fn"
        );
        assert_eq!(
            ok("arn:aws:lambda:us-east-1:123456789012:function:Fn:$LATEST"),
            "Fn"
        );
        assert_eq!(ok("123456789012:function:Fn:1"), "Fn");
        assert_eq!(ok("a:b:c"), "a:b:c");
        for bad in [
            "bad name!",
            "arn:aws:s3:::bucket",
            "arn:aws:lambda",
            "1:function:",
            "",
        ] {
            let e = normalize_sam_function_identifier(bad).unwrap_err();
            assert!(
                e.0.starts_with(&format!("1 validation error detected: Value '{bad}'")),
                "{bad}"
            );
        }
    }

    #[test]
    fn lambda_error_shape() {
        assert!(is_lambda_error_response(
            br#"{"errorType": "a", "errorMessage": "b"}"#
        ));
        assert!(is_lambda_error_response(
            br#"{"errorType": "a", "errorMessage": "b", "stackTrace": [], "cause": 1}"#
        ));
        assert!(is_lambda_error_response(
            br#"{"errorType": "a", "errorMessage": "b", "x": 1}"#
        ));
        assert!(!is_lambda_error_response(
            br#"{"errorType": "a", "errorMessage": "b", "requestId": "r", "stackTrace": []}"#
        ));
        assert!(!is_lambda_error_response(br#"{"errorType": "a"}"#));
        assert!(!is_lambda_error_response(b"[1]"));
        assert!(!is_lambda_error_response(b"nope"));
    }

    #[test]
    fn url_map() {
        assert_eq!(
            route("POST", "/2015-03-31/functions/Fn/invocations"),
            Route::Invoke("Fn".into())
        );
        assert_eq!(
            route("POST", "/2015-03-31/functions/a%2Fb/x/invocations"),
            Route::Invoke("a/b/x".into())
        );
        assert_eq!(
            route("GET", "/2015-03-31/functions/Fn/invocations"),
            Route::MethodNotAllowed
        );
        assert_eq!(
            route("OPTIONS", "/2015-03-31/functions/Fn/invocations"),
            Route::MethodNotAllowed
        );
        assert_eq!(
            route("POST", "/2015-03-31/functions//invocations"),
            Route::NotFound
        );
        assert_eq!(
            route("POST", "/2015-03-31/functions/Fn/invocations/"),
            Route::NotFound
        );
        assert_eq!(route("GET", "/"), Route::NotFound);
        assert_eq!(
            route("PUT", "/2025-12-01/durable-executions/x/stop"),
            Route::MethodNotAllowed
        );
        assert_eq!(
            route("GET", "/2025-12-01/durable-executions/x/stop"),
            Route::Durable("get_durable_execution", "x/stop".into())
        );
        assert_eq!(
            route("GET", "/2025-12-01/durable-executions/x/history"),
            Route::Durable("get_durable_execution_history", "x".into())
        );
        assert_eq!(
            route(
                "DELETE",
                "/2025-12-01/durable-execution-callbacks/a/succeed"
            ),
            Route::MethodNotAllowed
        );
        assert_eq!(
            route("GET", "/2025-12-01/durable-executions/"),
            Route::NotFound
        );
    }

    #[test]
    fn invoke_validation() {
        let mk = |body: &str, query: Option<&str>, log: Option<&str>| Request {
            method: "POST".into(),
            path: "/2015-03-31/functions/Fn/invocations".into(),
            query: query.map(str::to_owned),
            headers: log
                .map(|l| vec![("x-amz-log-type".to_string(), l.to_string())])
                .unwrap_or_default(),
            body: body.as_bytes().to_vec(),
            ..Default::default()
        };
        assert_eq!(validate_invoke(&mk("", None, None)).unwrap(), "{}");
        assert_eq!(
            validate_invoke(&mk("[1, NaN]", Some("&"), Some("None"))).unwrap(),
            "[1, NaN]"
        );
        assert_eq!(
            validate_invoke(&mk("nope", None, None)).unwrap_err().status,
            400
        );
        assert_eq!(
            validate_invoke(&mk("{}", Some("a"), None))
                .unwrap_err()
                .status,
            400
        );
        assert_eq!(
            validate_invoke(&mk("{}", None, Some("Tail")))
                .unwrap_err()
                .status,
            501
        );
    }
}
