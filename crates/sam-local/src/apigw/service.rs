//! `LocalApigwService`: URL map, request handler, static files.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::authorizer::{IdentityInput, LambdaAuthorizer, PAYLOAD_V1, PAYLOAD_V2, TOKEN};
use super::event::{self, ApiRequest};
use super::response::{self, ParseError};
use super::router::{percent_decode, Match, Router, Rule};
use super::{Api, Cors, Route, ANY_HTTP_METHODS, API, HTTP};
use crate::http_server::{Request, Response};
use crate::invoke::LocalLambdaRunner;
use crate::LocalError;

const STATIC_KEY: &str = "\u{0}static";

/// The local API: routes bound to a Lambda runner.
pub struct ApiService {
    api: Api,
    router: Router,
    /// `_dict_of_routes`: `(rule endpoint, method)` -> route.
    routes: HashMap<(String, String), Route>,
    runner: Arc<Mutex<LocalLambdaRunner>>,
    static_dir: Option<PathBuf>,
    port: u16,
}

/// How invoking a function failed, as the handler distinguishes it.
enum InvokeError {
    /// `LambdaResponseParseException` from a Lambda error payload.
    LambdaError,
    Local(LocalError),
}

impl ApiService {
    /// `LocalApigwService.create`.
    pub fn new(
        api: Api,
        runner: Arc<Mutex<LocalLambdaRunner>>,
        static_dir: Option<PathBuf>,
        port: u16,
    ) -> Self {
        let mut router = Router::default();
        let mut routes = HashMap::new();
        if static_dir.is_some() {
            // Flask's static route (`static_url_path=''`), registered first.
            router.add(Rule::new("/{filename+}", &["GET".into(), "HEAD".into()]));
        }
        let mut default_route = None;
        for r in &api.routes {
            if r.path == "$default" {
                default_route = Some(r.clone());
                continue;
            }
            router.add(Rule::new(&r.path, &r.methods));
            for m in &r.methods {
                routes.insert((r.path.clone(), m.clone()), r.clone());
            }
        }
        if let Some(d) = default_route {
            let taken: Vec<String> = api
                .routes
                .iter()
                .filter(|r| r.path == "/")
                .flat_map(|r| r.methods.clone())
                .collect();
            let root: Vec<String> = ANY_HTTP_METHODS
                .iter()
                .map(|s| s.to_string())
                .filter(|m| !taken.contains(m))
                .collect();
            let all: Vec<String> = ANY_HTTP_METHODS.iter().map(|s| s.to_string()).collect();
            for (path, methods) in [("/", root), ("/{any_path+}", all)] {
                router.add(Rule::new(path, &methods));
                for m in &methods {
                    let mut r = d.clone();
                    r.path = path.into();
                    r.methods = methods.clone();
                    r.event_type = HTTP.into();
                    r.is_default_route = true;
                    r.cors = None;
                    routes.insert((path.to_string(), m.clone()), r);
                }
            }
        }
        if static_dir.is_some() {
            routes.insert(
                (STATIC_KEY.into(), "GET".into()),
                Route::new(None, STATIC_KEY, &[]),
            );
        }
        ApiService {
            api,
            router,
            routes,
            runner,
            static_dir,
            port,
        }
    }

    pub fn api(&self) -> &Api {
        &self.api
    }

    /// Handle one request (Flask dispatch + `_request_handler`), logging it as werkzeug does.
    pub async fn handle(&self, req: Request) -> Response {
        let resp = self.dispatch(&req).await;
        let line = match &req.query {
            Some(q) => format!("{} {}?{} {}", req.method, req.path, q, req.version),
            None => format!("{} {} {}", req.method, req.path, req.version),
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let (y, mo, d, h, mi, s) = event::civil(now);
        // werkzeug's `log_request` (styled by status), through samcli's timestamped
        // handler. Written directly: the tracing formatter would escape the ANSI codes.
        let code = resp.status.to_string();
        let styles: &[&str] = match code.as_str() {
            c if c.starts_with('1') => &["1"],
            "200" => &[],
            "304" => &["36"],
            c if c.starts_with('3') => &["32"],
            "404" => &["33"],
            c if c.starts_with('4') => &["31", "1"],
            _ => &["35", "1"],
        };
        let styled = if styles.is_empty() {
            line
        } else {
            let pre: String = styles.iter().map(|c| format!("\u{1b}[{c}m")).collect();
            format!("{pre}{line}\u{1b}[0m")
        };
        eprintln!(
            "{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02} {} - - [{d:02}/{}/{y} {h:02}:{mi:02}:{s:02}] \"{styled}\" {code} -",
            req.remote_addr,
            event::MONTHS[(mo - 1) as usize],
        );
        resp
    }

    async fn dispatch(&self, http: &Request) -> Response {
        let mut req = ApiRequest::from_http(http, self.port);
        let (rule, args) = match self.router.find(&req.path, &req.method) {
            Match::Found(i, a) => (self.router.rule(i).clone(), a),
            _ => return response::route_not_found(),
        };
        if self.static_dir.is_some() && rule.endpoint == "/{filename+}" {
            let file = args.first().map(|(_, v)| v.clone()).unwrap_or_default();
            return self.static_file(&file, &req.method);
        }
        req.endpoint = rule.endpoint.clone();
        req.view_args = args;
        let Some(route) = self
            .routes
            .get(&(rule.endpoint.clone(), req.method.clone()))
        else {
            // upstream: KeyError in `_get_current_route` -> Flask 500 handler.
            return response::lambda_failure();
        };
        self.request_handler(&req, route).await
    }

    async fn request_handler(&self, req: &ApiRequest, route: &Route) -> Response {
        let origin = req.header("Origin").map(str::to_string);
        let cors = route.cors.as_ref().or(self.api.cors.as_ref());
        let cors_headers = Cors::to_headers(cors, origin.as_deref(), &route.event_type);
        if !matches!(
            route.payload_format_version.as_deref(),
            None | Some("1.0") | Some("2.0")
        ) {
            // PayloadFormatVersionValidateException -> Flask 500 handler.
            return response::lambda_failure();
        }
        if req.method == "OPTIONS" && cors.is_some() {
            return response::service_response(Vec::new(), cors_headers, 200);
        }
        let authorizer = route.authorizer.as_ref();
        if let Some(a) = authorizer {
            if !self.valid_identity_sources(req, route, a) {
                return response::missing_identity_sources();
            }
        }
        let Ok(mut event) = self.lambda_event(req, route) else {
            tracing::error!("UnicodeDecodeError while processing HTTP request");
            return response::lambda_failure();
        };
        if let Some(a) = authorizer {
            let auth_event = match self.authorizer_event(req, route, a) {
                Ok(e) => e,
                Err(()) => return response::lambda_failure(),
            };
            match self
                .run_authorizer(req, route, a, &auth_event, &mut event)
                .await
            {
                Ok(()) => {}
                Err(Some(resp)) => return resp,
                Err(None) => {}
            }
        }
        let Some(function) = route.function_name.clone() else {
            return response::lambda_failure();
        };
        let tenant = req.header("X-Amz-Tenant-Id").map(str::to_string);
        let output = match self.invoke(&function, &event, tenant.as_deref()).await {
            Ok(o) => o,
            Err(InvokeError::LambdaError) => return response::lambda_body_failure(),
            Err(InvokeError::Local(e)) => return local_error_response(e),
        };
        let parsed = if route.event_type == HTTP
            && matches!(route.payload_format_version.as_deref(), None | Some("2.0"))
        {
            response::parse_v2(&output)
        } else {
            response::parse_v1(
                &output,
                &self.api.binary_media_types,
                req.header("Accept"),
                &route.event_type,
            )
        };
        match parsed {
            Ok(mut p) => {
                response::update_headers(&mut p.headers, cors_headers);
                response::service_response(p.body, p.headers, p.status)
            }
            Err(ParseError(m)) => {
                tracing::error!("Invalid lambda response received: {m}");
                response::lambda_failure()
            }
        }
    }

    /// `_generate_lambda_event`.
    fn lambda_event(&self, req: &ApiRequest, route: &Route) -> Result<Value, ()> {
        let api = &self.api;
        if route.event_type == HTTP
            && matches!(route.payload_format_version.as_deref(), None | Some("2.0"))
        {
            let key = event::v2_route_key(&req.method, &req.endpoint, route.is_default_route);
            return event::construct_v2_event_http(
                req,
                &api.binary_media_types,
                api.stage_name.as_deref(),
                api.stage_variables.as_ref(),
                &key,
            );
        }
        let op = if route.event_type == API {
            route.operation_name.as_deref()
        } else {
            None
        };
        event::construct_v1_event(
            req,
            &api.binary_media_types,
            api.stage_name.as_deref(),
            api.stage_variables.as_ref(),
            op,
            &route.event_type,
        )
    }

    fn method_arn(&self, req: &ApiRequest) -> String {
        format!(
            "arn:aws:execute-api:us-east-1:123456789012:1234567890/{}/{}{}",
            self.api.stage_name.as_deref().unwrap_or("None"),
            req.method,
            req.path
        )
    }

    fn auth_context(&self, req: &ApiRequest, route: &Route, a: &LambdaAuthorizer) -> Value {
        if a.payload_version == PAYLOAD_V1 {
            let op = if route.event_type == API {
                route.operation_name.as_deref()
            } else {
                None
            };
            event::v1_context(req, self.api.stage_name.as_deref(), op)
        } else {
            let key = event::v2_route_key(&req.method, &req.endpoint, route.is_default_route);
            event::v2_context(req, &key, self.api.stage_name.as_deref(), true)
        }
    }

    fn valid_identity_sources(
        &self,
        req: &ApiRequest,
        route: &Route,
        a: &LambdaAuthorizer,
    ) -> bool {
        let ctx = self.auth_context(req, route, a);
        let header = |n: &str| req.header(n).map(str::to_string);
        let input = IdentityInput {
            header: &header,
            querystring: &req.query,
            context: &ctx,
            stage_variables: self.api.stage_variables.as_ref(),
        };
        a.identity_sources
            .iter()
            .all(|s| s.is_valid(&input, a.validation_string.as_deref()))
    }

    /// `_generate_lambda_authorizer_event`.
    fn authorizer_event(
        &self,
        req: &ApiRequest,
        route: &Route,
        a: &LambdaAuthorizer,
    ) -> Result<Value, ()> {
        let arn = self.method_arn(req);
        if a.kind == TOKEN {
            if a.identity_sources.len() != 1 {
                // InvalidSecurityDefinition -> Flask 500 handler.
                return Err(());
            }
            let header = |n: &str| req.header(n).map(str::to_string);
            let ctx = json!({});
            let input = IdentityInput {
                header: &header,
                querystring: "",
                context: &ctx,
                stage_variables: None,
            };
            let token = a.identity_sources[0]
                .find(&input)
                .unwrap_or_else(|| "None".into());
            return Ok(json!({"type": "TOKEN", "authorizationToken": token, "methodArn": arn}));
        }
        let mut ev = self.lambda_event(req, route)?;
        ev["type"] = json!("REQUEST");
        if route.event_type == API {
            ev["methodArn"] = json!(arn);
        } else {
            let ctx = self.auth_context(req, route, a);
            let header = |n: &str| req.header(n).map(str::to_string);
            let input = IdentityInput {
                header: &header,
                querystring: &req.query,
                context: &ctx,
                stage_variables: self.api.stage_variables.as_ref(),
            };
            let values: Vec<String> = a
                .identity_sources
                .iter()
                .filter_map(|s| s.find(&input))
                .collect();
            if a.payload_version == PAYLOAD_V2 {
                ev["identitySource"] = json!(values);
                ev["routeArn"] = json!(arn);
            } else {
                let joined = values.join(",");
                ev["identitySource"] = json!(joined);
                ev["authorizationToken"] = json!(joined);
                ev["methodArn"] = json!(arn);
            }
        }
        Ok(ev)
    }

    /// `_invoke_parse_lambda_authorizer` plus the handler's exception mapping. `Err(Some)`
    /// is the response to send; `Err(None)` continues without authorizer context (function
    /// not found, as upstream).
    async fn run_authorizer(
        &self,
        req: &ApiRequest,
        route: &Route,
        a: &LambdaAuthorizer,
        auth_event: &Value,
        event: &mut Value,
    ) -> Result<(), Option<Response>> {
        let fail =
            |m: &str| tracing::error!("Lambda authorizer failed to invoke successfully: {m}");
        let out = match self.invoke(&a.lambda_name, auth_event, None).await {
            Ok(o) => o,
            Err(InvokeError::Local(LocalError::FunctionNotFound(m))) => {
                tracing::warn!("Failed to find a Function to invoke a Lambda authorizer, verify that this Function is defined and exists locally in the template.");
                fail(&m);
                return Err(None);
            }
            Err(InvokeError::LambdaError) => return Err(Some(response::lambda_failure())),
            Err(InvokeError::Local(e)) => return Err(Some(local_error_response(e))),
        };
        let arn = self.method_arn(req);
        match a.is_valid_response(&out, &arn) {
            Ok(true) => {}
            Ok(false) => {
                fail(&format!("Request is not authorized for {arn}"));
                return Err(Some(response::authorizer_unauthorized()));
            }
            Err(m) => {
                fail(&m);
                return Err(Some(response::lambda_failure()));
            }
        }
        let ctx = match a.get_context(&out) {
            Ok(c) => c,
            Err(m) => {
                fail(&m);
                return Err(Some(response::lambda_failure()));
            }
        };
        let v2 = route.event_type == HTTP
            && matches!(route.payload_format_version.as_deref(), None | Some("2.0"));
        let auth = if v2 {
            json!({"lambda": ctx})
        } else {
            Value::Object(ctx)
        };
        if !event["requestContext"].is_object() {
            event["requestContext"] = json!({});
        }
        event["requestContext"]["authorizer"] = auth;
        Ok(())
    }

    /// `_invoke_lambda_function`.
    async fn invoke(
        &self,
        function: &str,
        ev: &Value,
        tenant_id: Option<&str>,
    ) -> Result<Vec<u8>, InvokeError> {
        let text = sam_template::pyjson::dumps(&event::sort_keys(ev), &Default::default());
        let out = {
            let mut runner = self.runner.lock().await;
            runner.set_tenant_id(tenant_id.map(str::to_string));
            runner
                .invoke(function, &text)
                .await
                .map_err(InvokeError::Local)?
        };
        if out.interrupted {
            return Err(InvokeError::Local(LocalError::User("interrupted".into())));
        }
        if response::is_lambda_error_response(&out.stdout) {
            return Err(InvokeError::LambdaError);
        }
        Ok(out.stdout)
    }

    /// Flask's static route over `static_dir`, confined to it: `..`, absolute and
    /// backslash paths, and anything resolving outside the directory are 404 (upstream's
    /// `safe_join` refusal); 404 is then the 403 `Missing Authentication Token`.
    fn static_file(&self, file: &str, method: &str) -> Response {
        let Some(dir) = &self.static_dir else {
            return response::route_not_found();
        };
        let Some(path) = safe_join(dir, file) else {
            return response::route_not_found();
        };
        let Ok(body) = std::fs::read(&path) else {
            return response::route_not_found();
        };
        let meta = std::fs::metadata(&path).ok();
        let mtime = meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        // werkzeug `send_file` with `SEND_FILE_MAX_AGE_DEFAULT = 0`.
        let mut resp = Response::new(
            200,
            if method == "HEAD" {
                Vec::new()
            } else {
                body.clone()
            },
        )
        .with_header("Content-Disposition", format!("inline; filename={name}"))
        .with_header("Content-Type", mime_type(&name))
        .with_header("Last-Modified", http_date(mtime))
        .with_header("Cache-Control", "no-cache, max-age=0")
        .with_header("Expires", http_date(now))
        .with_header("ETag", format!("\"{}-{}\"", mtime, body.len()))
        .with_header("Accept-Ranges", "bytes");
        if method == "HEAD" {
            resp = resp.with_header("Content-Length", body.len().to_string());
        }
        resp
    }
}

/// werkzeug `safe_join` plus a containment check on the resolved path.
pub fn safe_join(dir: &Path, file: &str) -> Option<PathBuf> {
    let file = percent_decode(file, false);
    if file.is_empty() || file.contains('\\') || file.contains('\0') || file.starts_with('/') {
        return None;
    }
    let rel = Path::new(&file);
    if rel
        .components()
        .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return None;
    }
    let base = dir.canonicalize().ok()?;
    let full = base.join(rel).canonicalize().ok()?;
    (full.starts_with(&base) && full.is_file()).then_some(full)
}

fn mime_type(name: &str) -> String {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    let (t, text) = match ext.as_str() {
        "html" | "htm" => ("text/html", true),
        "css" => ("text/css", true),
        "js" | "mjs" => ("text/javascript", true),
        "txt" => ("text/plain", true),
        "csv" => ("text/csv", true),
        "xml" => ("application/xml", false),
        "json" => ("application/json", false),
        "png" => ("image/png", false),
        "jpg" | "jpeg" => ("image/jpeg", false),
        "gif" => ("image/gif", false),
        "svg" => ("image/svg+xml", false),
        "ico" => ("image/vnd.microsoft.icon", false),
        "webp" => ("image/webp", false),
        "pdf" => ("application/pdf", false),
        "wasm" => ("application/wasm", false),
        _ => ("application/octet-stream", false),
    };
    if text {
        format!("{t}; charset=utf-8")
    } else {
        t.to_string()
    }
}

fn http_date(secs: u64) -> String {
    let (y, mo, d, h, mi, s) = event::civil(secs);
    let wd = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][((secs / 86400) % 7) as usize];
    format!(
        "{wd}, {d:02} {} {y} {h:02}:{mi:02}:{s:02} GMT",
        event::MONTHS[(mo - 1) as usize]
    )
}

/// The handler's `except` clauses for the function invoke.
fn local_error_response(e: LocalError) -> Response {
    match e {
        LocalError::FunctionNotFound(_) => response::lambda_not_found(),
        LocalError::User(m) if m.starts_with("Inline code is not supported") => {
            response::not_implemented_locally(
                "Inline code is not supported for sam local commands. Please write your code in a separate file.",
            )
        }
        LocalError::User(m) if m.contains("tenant ID") => {
            response::jsonify(400, &m)
        }
        LocalError::Docker(m) => response::container_creation_failed(&m),
        other => {
            tracing::debug!("Lambda execution failed {other}");
            response::lambda_failure()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_files_stay_inside_the_directory() {
        let d = tempfile::tempdir().unwrap();
        let pubdir = d.path().join("public");
        std::fs::create_dir_all(pubdir.join("sub")).unwrap();
        std::fs::write(pubdir.join("index.html"), "ok").unwrap();
        std::fs::write(pubdir.join("sub/a.txt"), "a").unwrap();
        std::fs::write(d.path().join("secret.txt"), "no").unwrap();
        assert!(safe_join(&pubdir, "index.html").is_some());
        assert!(safe_join(&pubdir, "sub/a.txt").is_some());
        assert!(safe_join(&pubdir, "./sub/a.txt").is_some());
        for bad in [
            "../secret.txt",
            "%2e%2e/secret.txt",
            "sub/../../secret.txt",
            "/etc/passwd",
            "..\\secret.txt",
            "sub",
            "missing.txt",
            "",
        ] {
            assert!(safe_join(&pubdir, bad).is_none(), "{bad}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(d.path().join("secret.txt"), pubdir.join("link.txt"))
                .unwrap();
            assert!(safe_join(&pubdir, "link.txt").is_none());
        }
    }

    /// Dispatch without Docker: routes that never reach a function.
    #[tokio::test]
    async fn dispatch_without_invoking() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("template.yaml"),
            "Transform: AWS::Serverless-2016-10-31\nGlobals:\n  Api:\n    Cors: \"'*'\"\nResources:\n  Fn:\n    Type: AWS::Serverless::Function\n    Properties:\n      CodeUri: app/\n      Handler: app.h\n      Runtime: python3.13\n      Events:\n        A:\n          Type: Api\n          Properties:\n            Path: /hello\n            Method: get\n",
        )
        .unwrap();
        std::fs::create_dir_all(d.path().join("public")).unwrap();
        std::fs::write(d.path().join("public/index.html"), "hi").unwrap();
        let opts = crate::LocalInvokeOptions {
            template_file: d.path().join("template.yaml"),
            ..Default::default()
        };
        let (stacks, _) = crate::providers::get_stacks(
            &opts.template_file,
            &crate::providers::StackOptions {
                parameter_overrides: Default::default(),
                global_parameter_overrides: Default::default(),
            },
        )
        .unwrap();
        let api = super::super::collect_api(&stacks, d.path(), false).unwrap();
        let Ok(runner) = LocalLambdaRunner::new(opts).await else {
            return; // no Docker client configuration on this host
        };
        let svc = ApiService::new(
            api,
            Arc::new(Mutex::new(runner)),
            Some(d.path().join("public")),
            3000,
        );
        let req = |method: &str, path: &str, headers: &[(&str, &str)]| Request {
            method: method.into(),
            path: path.into(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            host: "127.0.0.1:3000".into(),
            remote_addr: "127.0.0.1".into(),
            version: "HTTP/1.1".into(),
            ..Default::default()
        };
        let r = svc.handle(req("GET", "/missing/x", &[])).await;
        assert_eq!(
            (r.status, r.body.as_slice()),
            (
                403,
                &b"{\"message\":\"Missing Authentication Token\"}\n"[..]
            )
        );
        assert_eq!(svc.handle(req("POST", "/hello", &[])).await.status, 403);
        let r = svc.handle(req("GET", "/index.html", &[])).await;
        assert_eq!((r.status, r.body.as_slice()), (200, &b"hi"[..]));
        for bad in [
            "/../template.yaml",
            "/%2e%2e/template.yaml",
            "/..%2ftemplate.yaml",
        ] {
            assert_eq!(svc.handle(req("GET", bad, &[])).await.status, 403, "{bad}");
        }
        let r = svc
            .handle(req("OPTIONS", "/hello", &[("Origin", "https://x")]))
            .await;
        assert_eq!(r.status, 200);
        assert!(r
            .headers
            .contains(&("Access-Control-Allow-Origin".to_string(), "*".to_string())));
    }

    #[test]
    fn http_dates() {
        assert_eq!(http_date(0), "Thu, 01 Jan 1970 00:00:00 GMT");
        assert_eq!(mime_type("a.HTML"), "text/html; charset=utf-8");
    }
}
