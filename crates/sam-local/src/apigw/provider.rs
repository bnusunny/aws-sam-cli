//! API collection (`ApiProvider`, `ApiCollector`, `SamApiProvider`, `CfnApiProvider`,
//! `CfnBaseApiProvider`, `SwaggerReader`, `SwaggerParser`, `LambdaUri`).
//!
//! Upstream reads `Stack.resources`, i.e. the template after the SAM translator's plugins
//! (`DefaultDefinitionBodyPlugin`, the implicit REST/HTTP API plugins, `GlobalsPlugin`) and
//! the CLI intrinsic resolver. [`api_resources`] reproduces the parts of those plugins that
//! API collection can observe: the implicit `ServerlessRestApi` (StageName `Prod`) /
//! `ServerlessHttpApi`, skeleton definition bodies, and `Globals.Api` / `Globals.HttpApi`.

use std::path::Path;

use regex::Regex;
use serde_json::{json, Map, Value};

use super::authorizer::{self, LambdaAuthorizer, PAYLOAD_V1, PAYLOAD_V2, REQUEST, TOKEN};
use super::{Api, Cors, Route, ANY_HTTP_METHODS, API, HTTP};
use crate::LocalError;
use sam_providers::{self as providers, Stack};

const SERVERLESS_FUNCTION: &str = "AWS::Serverless::Function";
const SERVERLESS_API: &str = "AWS::Serverless::Api";
const SERVERLESS_HTTPAPI: &str = "AWS::Serverless::HttpApi";
const IMPLICIT_API: &str = "ServerlessRestApi";
const IMPLICIT_HTTP_API: &str = "ServerlessHttpApi";
const CFN_TYPES: &[&str] = &[
    "AWS::ApiGateway::RestApi",
    "AWS::ApiGateway::Stage",
    "AWS::ApiGateway::Resource",
    "AWS::ApiGateway::Method",
    "AWS::ApiGateway::Authorizer",
    "AWS::ApiGatewayV2::Api",
    "AWS::ApiGatewayV2::Integration",
    "AWS::ApiGatewayV2::Route",
    "AWS::ApiGatewayV2::Stage",
    "AWS::ApiGatewayV2::Authorizer",
];

/// `Globals.Api` properties (samtranslator `Globals.supported_properties`).
const API_GLOBALS: &[&str] = &[
    "Auth",
    "Name",
    "DefinitionUri",
    "CacheClusterEnabled",
    "CacheClusterSize",
    "MergeDefinitions",
    "Variables",
    "EndpointConfiguration",
    "MethodSettings",
    "BinaryMediaTypes",
    "MinimumCompressionSize",
    "Cors",
    "GatewayResponses",
    "AccessLogSetting",
    "CanarySetting",
    "TracingEnabled",
    "OpenApiVersion",
    "Domain",
    "AlwaysDeploy",
    "PropagateTags",
    "SecurityPolicy",
    "EndpointAccessMode",
];
const HTTP_API_GLOBALS: &[&str] = &[
    "Auth",
    "AccessLogSettings",
    "StageVariables",
    "Tags",
    "CorsConfiguration",
    "DefaultRouteSettings",
    "Domain",
    "RouteSettings",
    "FailOnWarnings",
    "PropagateTags",
];

fn user(msg: impl Into<String>) -> LocalError {
    LocalError::User(msg.into())
}

fn swagger_skeleton() -> Value {
    json!({"swagger": "2.0", "info": {"version": "1.0", "title": {"Ref": "AWS::StackName"}}, "paths": {}})
}

fn openapi_skeleton() -> Value {
    json!({"openapi": "3.0.1", "info": {"version": "1.0", "title": {"Ref": "AWS::StackName"}}, "paths": {}})
}

/// The plugin steps upstream's `SamTranslatorWrapper.run_plugins` applies that change what
/// API collection sees (raw template in, raw template out).
pub fn apply_api_plugins(template: &mut Value) {
    // LANGUAGE-EXTENSIONS: upstream expands Fn::ForEach & co. (expand_language_extensions)
    // before running these plugins; the cfn-language-extensions crate hooks in here.
    let Some(resources) = template.get_mut("Resources").and_then(Value::as_object_mut) else {
        return;
    };
    // DefaultDefinitionBodyPlugin.
    for r in resources.values_mut() {
        let ty = r
            .get("Type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if ty != SERVERLESS_API && ty != SERVERLESS_HTTPAPI {
            continue;
        }
        let Some(obj) = r.as_object_mut() else {
            continue;
        };
        let props = obj
            .entry("Properties")
            .or_insert_with(|| Value::Object(Map::new()));
        let Some(props) = props.as_object_mut() else {
            continue;
        };
        if super::truthy(props.get("DefinitionBody")) || super::truthy(props.get("DefinitionUri")) {
            continue;
        }
        let skel = if ty == SERVERLESS_API {
            swagger_skeleton()
        } else {
            openapi_skeleton()
        };
        props.insert("DefinitionBody".into(), skel);
        props.insert("__MANAGE_SWAGGER".into(), Value::Bool(true));
    }
    // Implicit REST and HTTP APIs.
    for (event_type, logical_id, id_prop, api_type) in [
        ("Api", IMPLICIT_API, "RestApiId", SERVERLESS_API),
        ("HttpApi", IMPLICIT_HTTP_API, "ApiId", SERVERLESS_HTTPAPI),
    ] {
        let existing = resources.get(logical_id).cloned();
        let mut paths = Map::new();
        for r in resources.values_mut() {
            if r.get("Type").and_then(Value::as_str) != Some(SERVERLESS_FUNCTION) {
                continue;
            }
            let Some(events) = r
                .get_mut("Properties")
                .and_then(|p| p.get_mut("Events"))
                .and_then(Value::as_object_mut)
            else {
                continue;
            };
            for ev in events.values_mut() {
                if ev.get("Type").and_then(Value::as_str) != Some(event_type) {
                    continue;
                }
                let Some(evo) = ev.as_object_mut() else {
                    continue;
                };
                if event_type == "HttpApi" && !evo.contains_key("Properties") {
                    evo.insert("Properties".into(), Value::Object(Map::new()));
                }
                let Some(props) = evo.get_mut("Properties").and_then(Value::as_object_mut) else {
                    continue;
                };
                if event_type == "Api" && props.is_empty() {
                    continue;
                }
                if !props.contains_key(id_prop) {
                    props.insert(id_prop.into(), json!({"Ref": logical_id}));
                }
                if event_type == "HttpApi" {
                    let p = props.get("Path").and_then(Value::as_str).unwrap_or("");
                    let m = props.get("Method").and_then(Value::as_str).unwrap_or("");
                    if p.is_empty() && m.is_empty() {
                        props.insert("Path".into(), json!("$default"));
                        props.insert("Method".into(), json!("x-amazon-apigateway-any-method"));
                    }
                }
                let targets_implicit = props.get(id_prop) == Some(&json!({"Ref": logical_id}))
                    || props.get(id_prop) == Some(&json!(logical_id));
                if targets_implicit {
                    if let (Some(p), Some(m)) = (
                        props.get("Path").and_then(Value::as_str),
                        props.get("Method").and_then(Value::as_str),
                    ) {
                        paths
                            .entry(p.to_string())
                            .or_insert_with(|| Value::Object(Map::new()))
                            .as_object_mut()
                            .map(|o| o.insert(m.to_lowercase(), json!({})));
                    }
                }
            }
        }
        if paths.is_empty() {
            match existing {
                Some(e) => {
                    resources.insert(logical_id.into(), e);
                }
                None => {
                    resources.remove(logical_id);
                }
            }
            continue;
        }
        let mut body = if api_type == SERVERLESS_API {
            swagger_skeleton()
        } else {
            openapi_skeleton()
        };
        body["paths"] = Value::Object(paths);
        let mut props = json!({"DefinitionBody": body, "__MANAGE_SWAGGER": true});
        if api_type == SERVERLESS_API {
            props["StageName"] = json!("Prod");
        }
        resources.insert(
            logical_id.into(),
            json!({"Type": api_type, "Properties": props}),
        );
    }
    // GlobalsPlugin for Api / HttpApi (Function globals are merged by the providers).
    let globals = template.get("Globals").cloned();
    let Some(resources) = template.get_mut("Resources").and_then(Value::as_object_mut) else {
        return;
    };
    for (section, ty, allowed) in [
        ("Api", SERVERLESS_API, API_GLOBALS),
        ("HttpApi", SERVERLESS_HTTPAPI, HTTP_API_GLOBALS),
    ] {
        let Some(Value::Object(g)) = globals.as_ref().and_then(|g| g.get(section)) else {
            continue;
        };
        let g: Map<String, Value> = g
            .iter()
            .filter(|(k, _)| allowed.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for r in resources.values_mut() {
            if r.get("Type").and_then(Value::as_str) != Some(ty) {
                continue;
            }
            let Some(obj) = r.as_object_mut() else {
                continue;
            };
            let props = obj
                .entry("Properties")
                .or_insert_with(|| Value::Object(Map::new()));
            let merged = sam_providers::globals::merge(&Value::Object(g.clone()), props, "");
            *props = merged;
        }
    }
}

/// `Stack.resources` as the API providers see it.
pub fn api_resources(stack: &Stack) -> Map<String, Value> {
    let mut t = stack.template.clone();
    apply_api_plugins(&mut t);
    let t = providers::processed_template(&t, &stack.parameters);
    match t.get("Resources") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    }
}

/// `LambdaUri.get_function_name`.
pub fn lambda_function_name(uri: Option<&Value>) -> Option<String> {
    let mut data = uri?.clone();
    if !super::truthy(Some(&data)) {
        return None;
    }
    if let Value::Object(m) = &data {
        if m.len() == 1 {
            if let Some(sub) = m.get("Fn::Sub") {
                let arn = match sub {
                    Value::Array(a) => a.first().cloned().unwrap_or(Value::Null),
                    other => other.clone(),
                };
                if let Value::String(s) = arn {
                    let re = Regex::new(r"\$\{([A-Za-z0-9]+)\.(Arn|Alias)\}").expect("static");
                    data = Value::String(
                        re.replace_all(
                            &s,
                            "arn:aws:lambda:$${AWS::Region}:123456789012:function:$1",
                        )
                        .into_owned(),
                    );
                }
            }
        }
    }
    let s = data.as_str()?;
    let arn_re =
        Regex::new(r"arn:aws:lambda:[^:]+:[^:]+:function:[^:/]+(?::[^/]+)?").expect("static");
    let generic = Regex::new(r"/functions/([^/]+)/invocations").expect("static");
    let arn = if let Some(m) = arn_re.find(s) {
        m.as_str().to_string()
    } else {
        generic.captures(s)?[1].to_string()
    };
    let name_re = Regex::new(r"^.*:function:([^:]*)").expect("static");
    let name = name_re.captures(&arn)?.get(1)?.as_str().to_string();
    if Regex::new(r"^\$\{stageVariables\..+\}")
        .expect("static")
        .is_match(&name)
    {
        return None;
    }
    Regex::new(r"^[a-zA-Z0-9\-_]+")
        .expect("static")
        .is_match(&name)
        .then_some(name)
}

/// `SwaggerReader.read`.
fn read_swagger(body: Option<&Value>, uri: Option<&Value>, cwd: &Path) -> Option<Value> {
    let mut swagger = None;
    if let Some(b) = body.filter(|b| super::truthy(Some(b))) {
        swagger = match b.get("Fn::Transform") {
            Some(t) if t.get("Name").and_then(Value::as_str) == Some("AWS::Include") => {
                download_swagger(t.get("Parameters").and_then(|p| p.get("Location")), cwd)
            }
            _ => Some(b.clone()),
        };
    }
    if !super::truthy(swagger.as_ref()) {
        if let Some(u) = uri.filter(|u| super::truthy(Some(u))) {
            swagger = download_swagger(Some(u), cwd);
        }
    }
    swagger
}

fn download_swagger(location: Option<&Value>, cwd: &Path) -> Option<Value> {
    let loc = location.filter(|l| super::truthy(Some(l)))?;
    let is_s3 = match loc {
        Value::Object(m) => m.get("Bucket").is_some() && m.get("Key").is_some(),
        Value::String(s) => s.starts_with("s3://"),
        _ => false,
    };
    if is_s3 {
        // shortcut: upstream downloads the document from S3 with boto3; sam-rs local
        // commands never call AWS, so S3-hosted definitions are skipped.
        tracing::warn!(
            "Swagger document at {} is in S3; sam-rs does not download it for local APIs",
            crate::py_repr(loc)
        );
        return None;
    }
    let path = cwd.join(loc.as_str()?);
    if !path.exists() {
        return None;
    }
    providers::load_template(&path).ok()
}

/// `SwaggerParser`.
struct SwaggerParser<'a> {
    swagger: &'a Value,
    stack_path: &'a str,
}

impl SwaggerParser<'_> {
    fn document_version(&self) -> String {
        let v = self
            .swagger
            .get("swagger")
            .filter(|v| super::truthy(Some(v)))
            .or_else(|| {
                self.swagger
                    .get("openapi")
                    .filter(|v| super::truthy(Some(v)))
            });
        v.map(super::py_str).unwrap_or_default()
    }

    fn binary_media_types(&self) -> Vec<Value> {
        match self.swagger.get("x-amazon-apigateway-binary-media-types") {
            Some(Value::Array(a)) => a.clone(),
            _ => Vec::new(),
        }
    }

    fn authorizers(&self, event_type: &str) -> Result<Vec<(String, LambdaAuthorizer)>, LocalError> {
        let version = self.document_version();
        let dict = if version.starts_with("2.") {
            self.swagger.get("securityDefinitions").cloned()
        } else if version.starts_with("3.") {
            self.swagger
                .get("components")
                .and_then(|c| c.get("securitySchemes"))
                .cloned()
        } else {
            return Err(user(format!(
                "An invalid OpenApi version was detected: '{version}', must be one of 2.x or 3.x"
            )));
        };
        let mut out = Vec::new();
        let Some(Value::Object(dict)) = dict else {
            return Ok(out);
        };
        for (name, props) in &dict {
            let Some(auth) = props
                .get("x-amazon-apigateway-authorizer")
                .filter(|a| super::truthy(Some(a)))
            else {
                tracing::warn!("Skip parsing unsupported authorizer '{name}'");
                continue;
            };
            let kind = auth
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            let mut payload = auth
                .get("authorizerPayloadFormatVersion")
                .and_then(Value::as_str)
                .map(str::to_string);
            if event_type == HTTP
                && !matches!(payload.as_deref(), Some(PAYLOAD_V1) | Some(PAYLOAD_V2))
            {
                return Err(user(format!(
                    "Authorizer '{name}' contains an invalid payload version"
                )));
            }
            if event_type == API {
                payload = Some(PAYLOAD_V1.into());
            }
            let Some(lambda) = lambda_function_name(auth.get("authorizerUri")) else {
                tracing::warn!(
                    "Unable to parse authorizerUri 'None' for authorizer '{name}', skipping"
                );
                continue;
            };
            if kind != TOKEN && kind != REQUEST {
                tracing::warn!("Lambda authorizer '{name}' type '{kind}' is unsupported, skipping");
                continue;
            }
            let sources = identity_sources(name, &kind, event_type, props, auth)?;
            let mut validation = auth
                .get("identityValidationExpression")
                .and_then(Value::as_str)
                .map(str::to_string);
            if event_type == HTTP && validation.is_some() {
                validation = None;
                tracing::warn!("Validation expressions is only available on REST APIs, ignoring for Lambda authorizer '{name}'");
            }
            let mut simple = auth
                .get("enableSimpleResponses")
                .cloned()
                .unwrap_or(json!(false));
            if event_type != HTTP || payload.as_deref() != Some(PAYLOAD_V2) || !simple.is_boolean()
            {
                simple = json!(false);
                if auth
                    .get("enableSimpleResponses")
                    .is_some_and(|v| !v.is_null())
                {
                    tracing::warn!("Simple responses are only available on HTTP APIs with payload version 2.0, ignoring for Lambda authorizer '{name}'");
                }
            }
            if sources.is_empty() && kind == TOKEN {
                tracing::warn!("Skip parsing Lambda authorizer '{name}', must contain valid identity sources for Rest Api based token authorizers");
                continue;
            }
            out.push((
                name.clone(),
                LambdaAuthorizer::new(
                    name,
                    &kind,
                    &lambda,
                    &sources,
                    payload.as_deref().unwrap_or(PAYLOAD_V1),
                    validation,
                    simple == json!(true),
                )?,
            ));
        }
        Ok(out)
    }

    fn default_authorizer(&self) -> Result<Option<String>, LocalError> {
        let version = self.document_version();
        let auths = match self.swagger.get("security") {
            Some(Value::Array(a)) if !a.is_empty() => a,
            _ => return Ok(None),
        };
        if !version.starts_with("3.") {
            return Err(user("Root level definition of default authorizers are only supported for API resources using an OpenApi 3.x body"));
        }
        if auths.len() > 1 {
            return Err(user(format!(
                "There must only be a single authorizer defined for a single route, found '{}'",
                auths.len()
            )));
        }
        match auths[0].as_object() {
            Some(o) if o.len() == 1 => Ok(o.keys().next().cloned()),
            _ => Err(user(
                "Invalid default security definition found, there must be an authorizer defined.",
            )),
        }
    }

    fn routes(&self, event_type: &str) -> Result<Vec<Route>, LocalError> {
        let mut out = Vec::new();
        let Some(Value::Object(paths)) = self.swagger.get("paths") else {
            return Ok(out);
        };
        for (full_path, cfg) in paths {
            let Some(cfg) = cfg.as_object() else { continue };
            for (method, mcfg) in cfg {
                let Some(integration) = aws_proxy_integration(mcfg) else {
                    continue;
                };
                let Some(function) = lambda_function_name(integration.get("uri")) else {
                    continue;
                };
                let normalized = if method.eq_ignore_ascii_case("x-amazon-apigateway-any-method") {
                    "ANY".to_string()
                } else {
                    method.clone()
                };
                let payload = integration.get("payloadFormatVersion").map(super::py_str);
                let mut authorizer_name = None;
                let mut use_default = true;
                if let Some(sec) = mcfg.get("security").filter(|v| !v.is_null()) {
                    let Some(list) = sec.as_array() else {
                        return Err(user(format!("Invalid security definition found, authorizers for path='{full_path}' method='{method}' must be a list")));
                    };
                    if list.len() > 1 {
                        return Err(user(format!("There must only be a single authorizer defined for path='{full_path}' method='{method}', found '{}'", list.len())));
                    }
                    if list.len() == 1 && list[0] != json!({}) {
                        match list[0].as_object() {
                            Some(o) if o.len() == 1 => {
                                authorizer_name = o.keys().next().cloned();
                            }
                            _ => return Err(user(format!("Invalid security definition found, authorizers for path='{full_path}' method='{method}' must contain an authorizer"))),
                        }
                    } else {
                        use_default = false;
                    }
                }
                let mut r = Route::new(Some(function), full_path, &[normalized]);
                r.event_type = event_type.to_string();
                r.payload_format_version = payload;
                r.operation_name = mcfg.get("operationId").map(super::py_str);
                r.stack_path = self.stack_path.to_string();
                r.authorizer_name = authorizer_name;
                r.use_default_authorizer = use_default;
                out.push(r);
            }
        }
        Ok(out)
    }
}

fn aws_proxy_integration(mcfg: &Value) -> Option<&Value> {
    let i = mcfg.get("x-amazon-apigateway-integration")?;
    let ty = i.get("type").and_then(Value::as_str)?;
    (super::truthy(Some(i)) && ty.to_lowercase() == "aws_proxy").then_some(i)
}

fn identity_sources(
    name: &str,
    kind: &str,
    event_type: &str,
    props: &Value,
    auth: &Value,
) -> Result<Vec<String>, LocalError> {
    let mut out = Vec::new();
    if kind == TOKEN {
        let header = props
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if props.get("in").and_then(Value::as_str) != Some("header") || header.is_none() {
            tracing::warn!("Missing properties for Lambda Authorizer '{name}', property 'in' must be set to 'header' and property 'name' must be provided");
        } else if event_type == HTTP {
            tracing::info!("Type 'token' for Lambda Authorizer '{name}' is unsupported ");
        } else if let Some(h) = header {
            out.push(format!("method.request.header.{h}"));
        }
    } else {
        let s = auth
            .get("identitySource")
            .and_then(Value::as_str)
            .unwrap_or("");
        for id in s.split(',').filter(|_| !s.is_empty()) {
            let id = id.trim();
            if !authorizer::validate_identity_source(id, event_type) {
                return Err(user(format!("Identity source '{id}' for Lambda Authorizer '{name}' is not a valid identity source, check the spelling/format.")));
            }
            out.push(id.to_string());
        }
    }
    Ok(out)
}

/// `ApiCollector`.
#[derive(Default)]
struct Collector {
    routes_per_resource: Vec<(String, Vec<Route>)>,
    authorizers: Vec<(String, Vec<(String, LambdaAuthorizer)>)>,
    default_authorizer: Vec<(String, String)>,
    binary_media_types: Vec<String>,
    stage_name: Option<String>,
    stage_variables: Option<Map<String, Value>>,
    cors: Option<Cors>,
}

impl Collector {
    fn add_routes(&mut self, id: &str, routes: Vec<Route>) {
        match self.routes_per_resource.iter_mut().find(|(k, _)| k == id) {
            Some((_, v)) => v.extend(routes),
            None => self.routes_per_resource.push((id.to_string(), routes)),
        }
    }
    fn add_authorizers(&mut self, id: &str, auths: Vec<(String, LambdaAuthorizer)>) {
        let entry = match self.authorizers.iter_mut().position(|(k, _)| k == id) {
            Some(i) => &mut self.authorizers[i].1,
            None => {
                self.authorizers.push((id.to_string(), Vec::new()));
                &mut self.authorizers.last_mut().expect("pushed").1
            }
        };
        for (n, a) in auths {
            entry.retain(|(k, _)| *k != n);
            entry.push((n, a));
        }
    }
    fn set_default_authorizer(&mut self, id: &str, name: &str) {
        self.default_authorizer.retain(|(k, _)| k != id);
        self.default_authorizer
            .push((id.to_string(), name.to_string()));
    }
    fn add_binary_media_types(&mut self, values: &[Value]) {
        for v in values {
            if let Value::String(s) = v {
                let n = s.replace("~1", "/");
                if !self.binary_media_types.contains(&n) {
                    self.binary_media_types.push(n);
                }
            }
        }
    }

    /// `_link_authorizers`.
    fn link_authorizers(&mut self) {
        for (api_id, routes) in &mut self.routes_per_resource {
            let auths = self
                .authorizers
                .iter()
                .find(|(k, _)| k == api_id)
                .map(|(_, v)| v.clone())
                .unwrap_or_default();
            let default = self
                .default_authorizer
                .iter()
                .find(|(k, _)| k == api_id)
                .map(|(_, v)| v.clone());
            for r in routes.iter_mut() {
                if r.authorizer_name.is_none() && !r.use_default_authorizer {
                    continue;
                }
                let lookup = r
                    .authorizer_name
                    .clone()
                    .or_else(|| default.clone())
                    .unwrap_or_default();
                if let Some((_, a)) = auths.iter().find(|(n, _)| *n == lookup) {
                    r.authorizer_name = Some(lookup);
                    r.authorizer = Some(a.clone());
                    continue;
                }
                if !lookup.is_empty() {
                    if lookup == "AWS_IAM" || lookup == "NONE" {
                        tracing::info!("Authorizer '{lookup}' for route '{}' is not supported for local emulation, requests will not be authorized", r.path);
                    } else {
                        tracing::warn!(
                            "Authorizer '{lookup}' for route '{}' was not found, skipping",
                            r.path
                        );
                    }
                    r.authorizer_name = None;
                }
            }
        }
    }
}

/// `SamApiProvider.merge_routes` (explicit APIs win over implicit ones, deeper stacks
/// first). Upstream returns `list(set(...))`, an unordered result; sam-rs keeps first-seen
/// order.
fn merge_routes(c: &Collector) -> Vec<Route> {
    let depth = |r: &Route| -> usize {
        if r.stack_path.is_empty() {
            0
        } else {
            r.stack_path.matches('/').count() + 1
        }
    };
    let (mut implicit, mut explicit) = (Vec::new(), Vec::new());
    for (id, routes) in &c.routes_per_resource {
        if id == IMPLICIT_API || id == IMPLICIT_HTTP_API {
            implicit.extend(routes.iter().cloned());
        } else {
            explicit.extend(routes.iter().cloned());
        }
    }
    explicit.sort_by_key(|r| std::cmp::Reverse(depth(r)));
    implicit.sort_by_key(|r| std::cmp::Reverse(depth(r)));
    let mut keys: Vec<(String, usize)> = Vec::new();
    let mut configs: Vec<Route> = Vec::new();
    for mut config in explicit.into_iter().chain(implicit) {
        let idx = configs.len();
        for m in config.methods.clone() {
            let key = format!("{}{m}", config.path);
            if let Some((_, prev)) = keys.iter().find(|(k, _)| *k == key) {
                let prev = &configs[*prev];
                if prev.payload_format_version.is_some() && config.payload_format_version.is_none()
                {
                    config.payload_format_version = prev.payload_format_version.clone();
                }
            }
        }
        configs.push(config);
        for m in configs[idx].methods.clone() {
            let key = format!("{}{m}", configs[idx].path);
            match keys.iter_mut().find(|(k, _)| *k == key) {
                Some(slot) => slot.1 = idx,
                None => keys.push((key, idx)),
            }
        }
    }
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for (_, i) in keys {
        if !seen.contains(&i) {
            seen.push(i);
            out.push(configs[i].clone());
        }
    }
    out
}

/// `ApiCollector.dedupe_function_routes`.
fn dedupe(routes: Vec<Route>) -> Vec<Route> {
    let mut grouped: Vec<(String, Route)> = Vec::new();
    for r in routes {
        let key = format!(
            "{}-{}-{}-{}",
            r.stack_path,
            r.function_name.as_deref().unwrap_or("None"),
            r.path,
            r.operation_name.as_deref().unwrap_or("")
        );
        let prev = grouped.iter().position(|(k, _)| *k == key);
        let mut methods = r.methods.clone();
        let mut cors = r.cors.clone();
        if let Some(i) = prev {
            methods.extend(grouped[i].1.methods.clone());
            if cors.is_none() {
                cors = grouped[i].1.cors.clone();
            }
        }
        methods.sort();
        let new = Route {
            methods,
            cors,
            is_default_route: false,
            use_default_authorizer: true,
            ..r
        };
        match prev {
            Some(i) => grouped[i].1 = new,
            None => grouped.push((key, new)),
        }
    }
    grouped.into_iter().map(|(_, r)| r).collect()
}

fn get_cors_prop(
    cors: &Map<String, Value>,
    name: &str,
    allow_bool: bool,
) -> Result<Option<String>, LocalError> {
    let Some(mut prop) = cors.get(name).filter(|v| super::truthy(Some(v))).cloned() else {
        return Ok(None);
    };
    if allow_bool && prop.is_boolean() {
        prop = json!("'true'");
    }
    let Some(s) = prop.as_str().filter(|s| !s.starts_with('!')) else {
        tracing::warn!("CORS Property {name} was not fully resolved. Will proceed as if the Property was not defined.");
        return Ok(None);
    };
    if !(s.starts_with('\'') && s.ends_with('\'')) {
        return Err(user(format!(
            "{name} must be a quoted string (i.e. \"'value'\" is correct, but \"value\" is not)."
        )));
    }
    Ok(Some(s.trim_matches('\'').to_string()))
}

fn all_methods_sorted() -> String {
    let mut m: Vec<&str> = ANY_HTTP_METHODS.to_vec();
    m.sort();
    m.join(",")
}

/// `normalize_cors_allow_methods`.
fn normalize_cors_methods(v: &Value) -> Result<String, LocalError> {
    let list: Vec<String> = match v {
        Value::String(s) if s == "*" => return Ok(all_methods_sorted()),
        Value::String(s) => s.split(',').map(str::to_string).collect(),
        Value::Array(a) => {
            if a.iter().any(|x| x == "*") {
                return Ok(all_methods_sorted());
            }
            a.iter().map(super::py_str).collect()
        }
        other => vec![super::py_str(other)],
    };
    let mut out = Vec::new();
    for m in list {
        let n = m.trim().to_uppercase();
        if !ANY_HTTP_METHODS.contains(&n.as_str()) {
            return Err(user(format!("The method {n} is not a valid CORS method")));
        }
        out.push(n);
    }
    if !out.iter().any(|m| m == "OPTIONS") {
        out.push("OPTIONS".into());
    }
    out.sort();
    Ok(out.join(","))
}

/// `extract_cors` (REST).
fn extract_cors(prop: Option<&Value>) -> Result<Option<Cors>, LocalError> {
    match prop {
        Some(Value::Object(m)) if !m.is_empty() => {
            let methods = match get_cors_prop(m, "AllowMethods", false)? {
                Some(s) => normalize_cors_methods(&Value::String(s))?,
                None => all_methods_sorted(),
            };
            Ok(Some(Cors {
                allow_origin: get_cors_prop(m, "AllowOrigin", false)?,
                allow_methods: Some(methods),
                allow_headers: get_cors_prop(m, "AllowHeaders", false)?,
                allow_credentials: get_cors_prop(m, "AllowCredentials", true)?,
                max_age: get_cors_prop(m, "MaxAge", false)?.map(Value::String),
            }))
        }
        Some(Value::String(s)) if !s.is_empty() => {
            if !(s.starts_with('\'') && s.ends_with('\'')) {
                return Err(user(
                    "Cors Properties must be a quoted string (i.e. \"'*'\" is correct, but \"*\" is not).",
                ));
            }
            Ok(Some(Cors {
                allow_origin: Some(s.trim_matches('\'').to_string()),
                allow_methods: Some(all_methods_sorted()),
                ..Default::default()
            }))
        }
        _ => Ok(None),
    }
}

/// `extract_cors_http`.
fn extract_cors_http(prop: Option<&Value>) -> Result<Option<Cors>, LocalError> {
    match prop {
        Some(Value::Object(m)) if !m.is_empty() => {
            let get = |k: &str, ok: fn(&Value) -> bool| -> Option<Value> {
                let v = m.get(k).filter(|v| super::truthy(Some(v)))?;
                if !ok(v) {
                    tracing::warn!("CORS Property {k} was not fully resolved. Will proceed as if the Property was not defined.");
                    return None;
                }
                Some(v.clone())
            };
            let join = |v: Option<Value>| -> Option<String> {
                v.and_then(|v| {
                    v.as_array()
                        .map(|a| a.iter().map(super::py_str).collect::<Vec<_>>().join(","))
                })
            };
            let methods = match get("AllowMethods", Value::is_array) {
                Some(v) => normalize_cors_methods(&v)?,
                None => all_methods_sorted(),
            };
            Ok(Some(Cors {
                allow_origin: join(get("AllowOrigins", Value::is_array)),
                allow_methods: Some(methods),
                allow_headers: join(get("AllowHeaders", Value::is_array)),
                allow_credentials: get("AllowCredentials", Value::is_boolean)
                    .filter(|v| super::truthy(Some(v)))
                    .map(|_| "true".to_string()),
                max_age: get("MaxAge", |v| v.is_i64() || v.is_u64()),
            }))
        }
        Some(Value::Bool(true)) => Ok(Some(Cors {
            allow_origin: Some("*".into()),
            allow_methods: Some(all_methods_sorted()),
            ..Default::default()
        })),
        _ => Ok(None),
    }
}

#[allow(clippy::too_many_arguments)]
fn extract_swagger_route(
    c: &mut Collector,
    stack_path: &str,
    logical_id: &str,
    body: Option<&Value>,
    uri: Option<&Value>,
    binary_media: Option<&Value>,
    cwd: &Path,
    event_type: &str,
    disable_authorizer: bool,
) -> Result<(), LocalError> {
    let swagger = read_swagger(body, uri, cwd).unwrap_or(json!({}));
    let swagger = if swagger.is_object() {
        swagger
    } else {
        json!({})
    };
    let parser = SwaggerParser {
        swagger: &swagger,
        stack_path,
    };
    if !disable_authorizer {
        let auths = parser.authorizers(event_type)?;
        let default = parser.default_authorizer()?;
        c.add_authorizers(logical_id, auths);
        if let Some(d) = default {
            c.set_default_authorizer(logical_id, &d);
        }
    }
    let routes = parser.routes(event_type)?;
    c.add_routes(logical_id, routes);
    c.add_binary_media_types(&parser.binary_media_types());
    if let Some(Value::Array(b)) = binary_media {
        c.add_binary_media_types(b);
    }
    Ok(())
}

/// `ApiProvider(stacks, cwd, disable_authorizer).api`.
pub fn collect_api(
    stacks: &[Stack],
    cwd: &Path,
    disable_authorizer: bool,
) -> Result<Api, LocalError> {
    let all: Vec<(String, Map<String, Value>)> = stacks
        .iter()
        .map(|s| (s.stack_path(), api_resources(s)))
        .collect();
    let mut sam = true;
    'find: for (_, res) in &all {
        for r in res.values() {
            let ty = r.get("Type").and_then(Value::as_str).unwrap_or("");
            if [SERVERLESS_FUNCTION, SERVERLESS_API, SERVERLESS_HTTPAPI].contains(&ty) {
                break 'find;
            }
            if CFN_TYPES.contains(&ty) {
                sam = false;
                break 'find;
            }
        }
    }
    let mut c = Collector::default();
    if sam {
        for (sp, res) in &all {
            for (id, r) in res {
                match r.get("Type").and_then(Value::as_str) {
                    Some(SERVERLESS_FUNCTION) => {
                        function_routes(&mut c, sp, id, r, disable_authorizer)?
                    }
                    Some(SERVERLESS_API) => {
                        serverless_api(&mut c, sp, id, r, cwd, disable_authorizer, API)?
                    }
                    Some(SERVERLESS_HTTPAPI) => {
                        serverless_api(&mut c, sp, id, r, cwd, disable_authorizer, HTTP)?
                    }
                    _ => {}
                }
            }
        }
    } else {
        for (sp, res) in &all {
            cfn_resources(&mut c, sp, res, cwd, disable_authorizer)?;
        }
    }
    c.link_authorizers();
    let routes = if sam {
        merge_routes(&c)
    } else {
        c.routes_per_resource
            .iter()
            .flat_map(|(_, r)| r.iter().cloned())
            .collect()
    };
    let mut routes = dedupe(routes);
    if c.cors.is_some() {
        for r in &mut routes {
            if !r.methods.iter().any(|m| m == "OPTIONS") {
                r.methods.push("OPTIONS".into());
            }
        }
    }
    if c.authorizers.iter().any(|(_, a)| !a.is_empty()) {
        // `Colored().color_log(.., Colors.WARNING)`: yellow, written directly (the tracing
        // formatter escapes ANSI codes; review M2).
        eprintln!("\x1b[33m\nAWS SAM CLI does not guarantee 100% fidelity between authorizers locally \nand authorizers deployed on AWS. Any application critical behavior should\nbe validated thoroughly before deploying to production.\n\nTesting application behaviour against authorizers deployed on AWS can be done using the sam sync command.\n\x1b[0m");
    }
    Ok(Api {
        routes,
        cors: c.cors,
        binary_media_types: c.binary_media_types,
        stage_name: c.stage_name,
        stage_variables: c.stage_variables,
    })
}

fn props(r: &Value) -> Map<String, Value> {
    r.get("Properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn str_prop(p: &Map<String, Value>, k: &str) -> Option<String> {
    p.get(k).and_then(Value::as_str).map(str::to_string)
}

fn function_routes(
    c: &mut Collector,
    stack_path: &str,
    id: &str,
    r: &Value,
    disable_authorizer: bool,
) -> Result<(), LocalError> {
    let p = props(r);
    let Some(Value::Object(events)) = p.get("Events") else {
        return Ok(());
    };
    for ev in events.values() {
        let ty = ev.get("Type").and_then(Value::as_str).unwrap_or("");
        if ty != "Api" && ty != "HttpApi" {
            continue;
        }
        let ep = ev
            .get("Properties")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let path = str_prop(&ep, "Path").unwrap_or_else(|| "None".into());
        let method = str_prop(&ep, "Method").unwrap_or_else(|| "None".into());
        let (api_id, payload) = if ty == "Api" {
            (
                ep.get("RestApiId").cloned().unwrap_or(json!(IMPLICIT_API)),
                None,
            )
        } else {
            (
                ep.get("ApiId").cloned().unwrap_or(json!(IMPLICIT_HTTP_API)),
                ep.get("PayloadFormatVersion").map(super::py_str),
            )
        };
        let api_id = match api_id {
            Value::Object(m) if m.contains_key("Ref") => m["Ref"].clone(),
            other => other,
        };
        let Value::String(api_id) = api_id else {
            return Err(user(format!("RestApiId property of resource with logicalId '{id}' is invalid. It should either be a LogicalId string or a Ref of a Logical Id string")));
        };
        let mut auth_name = ep
            .get("Auth")
            .and_then(|a| a.get("Authorizer"))
            .map(super::py_str);
        let mut use_default = true;
        if auth_name.as_deref() == Some("NONE") || disable_authorizer {
            use_default = false;
            auth_name = None;
        }
        let mut route = Route::new(Some(id.to_string()), &path, &[method]);
        route.event_type = ty.to_string();
        route.payload_format_version = payload;
        route.stack_path = stack_path.to_string();
        route.authorizer_name = auth_name;
        route.use_default_authorizer = use_default;
        c.add_routes(&api_id, vec![route]);
    }
    Ok(())
}

fn serverless_api(
    c: &mut Collector,
    stack_path: &str,
    id: &str,
    r: &Value,
    cwd: &Path,
    disable_authorizer: bool,
    event_type: &str,
) -> Result<(), LocalError> {
    let p = props(r);
    let body = p.get("DefinitionBody");
    let uri = p.get("DefinitionUri");
    let (cors, stage_variables) = if event_type == API {
        (extract_cors(p.get("Cors"))?, p.get("Variables"))
    } else {
        (
            extract_cors_http(p.get("CorsConfiguration"))?,
            p.get("StageVariables"),
        )
    };
    if !super::truthy(body) && !super::truthy(uri) {
        return Ok(());
    }
    let binary = if event_type == API {
        p.get("BinaryMediaTypes")
    } else {
        None
    };
    extract_swagger_route(
        c,
        stack_path,
        id,
        body,
        uri,
        binary,
        cwd,
        event_type,
        disable_authorizer,
    )?;
    c.stage_name = p.get("StageName").map(super::py_str);
    c.stage_variables = stage_variables.and_then(Value::as_object).cloned();
    c.cors = cors;
    let auth = p.get("Auth").filter(|a| super::truthy(Some(a)));
    let Some(auth) = auth.filter(|_| !disable_authorizer) else {
        return Ok(());
    };
    if let Some(d) = auth
        .get("DefaultAuthorizer")
        .filter(|v| super::truthy(Some(v)))
    {
        c.set_default_authorizer(id, &super::py_str(d));
    }
    let prefix = if event_type == API { "method." } else { "$" };
    let mut found = Vec::new();
    if let Some(Value::Object(auths)) = auth.get("Authorizers") {
        for (name, ap) in auths {
            let kind = ap
                .get("FunctionPayloadType")
                .map(super::py_str)
                .unwrap_or_else(|| "TOKEN".into());
            let identity = ap.get("Identity").cloned().unwrap_or(json!({}));
            let Some(arn) = ap.get("FunctionArn").filter(|v| super::truthy(Some(v))) else {
                continue;
            };
            let Some(function) = lambda_function_name(Some(arn)) else {
                tracing::warn!("Unable to parse the Lambda ARN for Authorizer '{name}', skipping");
                continue;
            };
            if kind == "REQUEST" || event_type == HTTP {
                found.push((
                    name.clone(),
                    request_authorizer(name, &function, prefix, ap, event_type)?,
                ));
            } else if kind == "TOKEN" {
                let validation = identity.get("ValidationExpression").map(super::py_str);
                let header = identity
                    .get("Header")
                    .map(super::py_str)
                    .unwrap_or_else(|| "Authorization".into());
                found.push((
                    name.clone(),
                    LambdaAuthorizer::new(
                        name,
                        TOKEN,
                        &function,
                        &[format!("{prefix}request.header.{header}")],
                        PAYLOAD_V1,
                        validation,
                        false,
                    )?,
                ));
            }
        }
    }
    c.add_authorizers(id, found);
    Ok(())
}

fn request_authorizer(
    name: &str,
    function: &str,
    prefix: &str,
    ap: &Value,
    event_type: &str,
) -> Result<LambdaAuthorizer, LocalError> {
    let payload = ap.get("AuthorizerPayloadFormatVersion");
    if payload.is_some_and(|p| !p.is_null() && !p.is_string()) {
        return Err(user(format!("'AuthorizerPayloadFormatVersion' must be of type string for Lambda Authorizer '{name}'.")));
    }
    let payload = payload.and_then(Value::as_str);
    if !matches!(payload, Some(PAYLOAD_V1) | Some(PAYLOAD_V2)) && event_type == HTTP {
        return Err(user(format!("Lambda Authorizer '{name}' must contain a valid 'AuthorizerPayloadFormatVersion' for HTTP APIs.")));
    }
    let simple = super::truthy(ap.get("EnableSimpleResponses"));
    if simple && payload == Some(PAYLOAD_V1) {
        return Err(user(format!("EnableSimpleResponses must be used with the 2.0 payload format version in Lambda Authorizer '{name}'.")));
    }
    let identity = ap.get("Identity").cloned().unwrap_or(json!({}));
    let list = |k: &str| -> Vec<String> {
        identity
            .get(k)
            .and_then(Value::as_array)
            .map(|a| a.iter().map(super::py_str).collect())
            .unwrap_or_default()
    };
    let mut sources = Vec::new();
    for q in list("QueryStrings") {
        sources.push(format!("{prefix}request.querystring.{q}"));
    }
    for h in list("Headers") {
        sources.push(format!("{prefix}request.header.{h}"));
    }
    let p2 = if event_type == HTTP { "$" } else { "" };
    for x in list("Context") {
        sources.push(format!("{p2}context.{x}"));
    }
    for s in list("StageVariables") {
        sources.push(format!("{p2}stageVariables.{s}"));
    }
    LambdaAuthorizer::new(
        name,
        REQUEST,
        function,
        &sources,
        payload.unwrap_or(PAYLOAD_V1),
        None,
        simple,
    )
}

fn cfn_resources(
    c: &mut Collector,
    stack_path: &str,
    res: &Map<String, Value>,
    cwd: &Path,
    disable_authorizer: bool,
) -> Result<(), LocalError> {
    for (id, r) in res {
        let p = props(r);
        match r.get("Type").and_then(Value::as_str).unwrap_or("") {
            "AWS::ApiGateway::RestApi" => {
                let body = p.get("Body");
                let loc = p.get("BodyS3Location");
                if super::truthy(body) || super::truthy(loc) {
                    extract_swagger_route(
                        c,
                        stack_path,
                        id,
                        body,
                        loc,
                        p.get("BinaryMediaTypes"),
                        cwd,
                        API,
                        false,
                    )?;
                }
            }
            "AWS::ApiGateway::Stage" => {
                let api = str_prop(&p, "RestApiId")
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        user("The AWS::ApiGateway::Stage must have a RestApiId property")
                    })?;
                if res
                    .get(&api)
                    .and_then(|r| r.get("Type"))
                    .and_then(Value::as_str)
                    != Some("AWS::ApiGateway::RestApi")
                {
                    return Err(user(format!("The AWS::ApiGateway::Stage must have a valid RestApiId that points to RestApi resource {api}")));
                }
                c.stage_name = p.get("StageName").map(super::py_str);
                c.stage_variables = p.get("Variables").and_then(Value::as_object).cloned();
            }
            "AWS::ApiGateway::Method" => {
                cfn_method(c, stack_path, res, id, &p, disable_authorizer)?
            }
            "AWS::ApiGateway::Authorizer" if !disable_authorizer => cfn_authorizer_v1(c, id, &p)?,
            "AWS::ApiGatewayV2::Api" => {
                let body = p.get("Body");
                let loc = p.get("BodyS3Location");
                let cors = extract_cors_http(p.get("CorsConfiguration"))?;
                if !super::truthy(body) && !super::truthy(loc) {
                    if cors.is_some() {
                        c.cors = cors;
                    }
                    if p.get("Target").is_some_and(|t| super::truthy(Some(t)))
                        && str_prop(&p, "ProtocolType").as_deref() == Some("HTTP")
                    {
                        let (m, path) = parse_route_key(p.get("RouteKey").and_then(Value::as_str))?;
                        let mut route =
                            Route::new(lambda_function_name(p.get("Target")), &path, &[m]);
                        route.event_type = HTTP.into();
                        route.stack_path = stack_path.to_string();
                        c.add_routes(id, vec![route]);
                    }
                    continue;
                }
                extract_swagger_route(
                    c,
                    stack_path,
                    id,
                    body,
                    loc,
                    None,
                    cwd,
                    HTTP,
                    disable_authorizer,
                )?;
            }
            "AWS::ApiGatewayV2::Route" => {
                let Some(target) = str_prop(&p, "Target").filter(|t| !t.is_empty()) else {
                    continue;
                };
                let integration = target.split('/').nth(1).unwrap_or("").trim().to_string();
                let (function, payload) = match res.get(&integration) {
                    Some(ir)
                        if ir.get("Type").and_then(Value::as_str)
                            == Some("AWS::ApiGatewayV2::Integration") =>
                    {
                        let ip = props(ir);
                        match ip.get("IntegrationUri") {
                            Some(Value::String(u)) if !u.is_empty() => (
                                lambda_function_name(Some(&Value::String(u.clone()))),
                                ip.get("PayloadFormatVersion").map(super::py_str),
                            ),
                            _ => (None, None),
                        }
                    }
                    _ => (None, None),
                };
                let key = str_prop(&p, "RouteKey");
                let (m, path) = parse_route_key(key.as_deref())?;
                let mut route = Route::new(function, &path, &[m]);
                route.event_type = HTTP.into();
                route.payload_format_version = payload;
                route.operation_name = str_prop(&p, "OperationName");
                route.stack_path = stack_path.to_string();
                route.authorizer_name = if disable_authorizer {
                    None
                } else {
                    str_prop(&p, "AuthorizerId")
                };
                let api = str_prop(&p, "ApiId").unwrap_or_else(|| "None".into());
                c.add_routes(&api, vec![route]);
            }
            "AWS::ApiGatewayV2::Stage" => {
                let api = str_prop(&p, "ApiId")
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        user("The AWS::ApiGatewayV2::Stage must have a ApiId property")
                    })?;
                if res
                    .get(&api)
                    .and_then(|r| r.get("Type"))
                    .and_then(Value::as_str)
                    != Some("AWS::ApiGatewayV2::Api")
                {
                    return Err(user(format!("The AWS::ApiGatewayV2::Stage must have a valid ApiId that points to Api resource {api}")));
                }
                c.stage_name = p.get("StageName").map(super::py_str);
                c.stage_variables = p.get("Variables").and_then(Value::as_object).cloned();
            }
            "AWS::ApiGatewayV2::Authorizer" if !disable_authorizer => cfn_authorizer_v2(c, id, &p)?,
            _ => {}
        }
    }
    Ok(())
}

fn parse_route_key(key: Option<&str>) -> Result<(String, String), LocalError> {
    match key {
        None | Some("") | Some("$default") => {
            Ok(("X-AMAZON-APIGATEWAY-ANY-METHOD".into(), "$default".into()))
        }
        Some(k) => {
            let parts: Vec<&str> = k.split_whitespace().collect();
            match parts.as_slice() {
                [m, p] => Ok((m.to_string(), p.to_string())),
                _ => Err(user(format!(
                    "The AWS::ApiGatewayV2::Route does not have a correct route key {k}"
                ))),
            }
        }
    }
}

fn resolve_resource_path(res: &Map<String, Value>, r: &Value, current: &str) -> String {
    let p = props(r);
    let parent_id = p
        .get("ParentId")
        .map(super::py_str)
        .unwrap_or_else(|| "None".into());
    let part = p
        .get("PathPart")
        .map(super::py_str)
        .unwrap_or_else(|| "None".into());
    match res.get(&parent_id) {
        Some(parent) => resolve_resource_path(res, parent, &format!("/{part}{current}")),
        None if p.get("ParentId").is_some_and(|v| super::truthy(Some(v))) => {
            format!("{parent_id}{part}{current}")
        }
        None => format!("/{part}{current}"),
    }
}

fn cfn_method(
    c: &mut Collector,
    stack_path: &str,
    res: &Map<String, Value>,
    id: &str,
    p: &Map<String, Value>,
    disable_authorizer: bool,
) -> Result<(), LocalError> {
    let method = p
        .get("HttpMethod")
        .map(super::py_str)
        .unwrap_or_else(|| "None".into());
    let mut path = "/".to_string();
    if let Some(Value::String(rid)) = p.get("ResourceId") {
        path = match res.get(rid) {
            Some(r) => resolve_resource_path(res, r, ""),
            None => rid.clone(),
        };
    }
    let integration = p.get("Integration").cloned().unwrap_or(json!({}));
    let mut cors = None;
    if let Some(Value::Array(responses)) = integration.get("IntegrationResponses") {
        for resp in responses {
            if let Some(Value::Object(params)) = resp
                .get("ResponseParameters")
                .filter(|v| super::truthy(Some(v)))
            {
                let h = |n: &str| params.get(&format!("method.response.header.{n}")).cloned();
                let mut m = Map::new();
                for (k, hn) in [
                    ("AllowHeaders", super::CORS_HEADERS_HEADER),
                    ("AllowMethods", super::CORS_METHODS_HEADER),
                    ("AllowOrigin", super::CORS_ORIGIN_HEADER),
                    ("AllowCredentials", super::CORS_CREDENTIALS_HEADER),
                    ("MaxAge", super::CORS_MAX_AGE_HEADER),
                ] {
                    if let Some(v) = h(hn) {
                        m.insert(k.into(), v);
                    }
                }
                cors = if m.values().all(Value::is_null) {
                    None
                } else {
                    extract_cors(Some(&Value::Object(m)))?
                };
            }
        }
    }
    if cors.is_some() && method != "OPTIONS" {
        c.cors = cors.clone();
    }
    if integration.get("ContentHandling").and_then(Value::as_str) == Some("CONVERT_TO_BINARY") {
        if let Some(ct) = integration
            .get("ContentType")
            .filter(|v| super::truthy(Some(v)))
        {
            c.add_binary_media_types(std::slice::from_ref(ct));
        }
    }
    let mut route = Route::new(
        lambda_function_name(integration.get("Uri")),
        &path,
        std::slice::from_ref(&method),
    );
    route.operation_name = p.get("OperationName").map(super::py_str);
    route.stack_path = stack_path.to_string();
    route.authorizer_name = if disable_authorizer {
        None
    } else {
        p.get("AuthorizerId").map(super::py_str)
    };
    route.cors = if method == "OPTIONS" { cors } else { None };
    let api = p
        .get("RestApiId")
        .map(super::py_str)
        .unwrap_or_else(|| "None".into());
    c.add_routes(&api, vec![route]);
    let _ = id;
    Ok(())
}

fn common_authorizer_props(
    id: &str,
    p: &Map<String, Value>,
    type_key: &str,
    api_key: &str,
) -> Result<(), LocalError> {
    if !super::truthy(p.get(type_key)) {
        return Err(user(format!("Authorizer '{id}' is missing the '{type_key}' property, an Authorizer type must be defined.")));
    }
    if !super::truthy(p.get(api_key)) {
        return Err(user(format!(
            "Authorizer '{id}' is missing the '{api_key}' property, this must be defined."
        )));
    }
    if !super::truthy(p.get("Name")) {
        return Err(user(format!(
            "Authorizer '{id}' is missing the 'Name' property, the Name must be defined."
        )));
    }
    Ok(())
}

/// `LambdaAuthorizerV1Validator.validate` + `_extract_cloud_formation_authorizer`.
fn cfn_authorizer_v1(
    c: &mut Collector,
    id: &str,
    p: &Map<String, Value>,
) -> Result<(), LocalError> {
    let ty = p.get("Type").map(super::py_str).unwrap_or_default();
    common_authorizer_props(id, p, "Type", "RestApiId")?;
    if ty != "TOKEN" && ty != "REQUEST" {
        tracing::warn!("Authorizer '{id}' with type '{ty}' is currently not supported. Only Lambda Authorizers of type TOKEN and REQUEST are supported.");
        return Ok(());
    }
    if !super::truthy(p.get("AuthorizerUri")) {
        return Err(user(format!("Authorizer '{id}' is missing the 'AuthorizerUri' property, a valid Lambda ARN must be provided.")));
    }
    let Some(function) = lambda_function_name(p.get("AuthorizerUri")) else {
        tracing::warn!("Was not able to resolve Lambda function ARN for Authorizer '{id}'. Double check the ARN format, or use more simple intrinsics.");
        return Ok(());
    };
    let src = p.get("IdentitySource");
    if src.is_none_or(Value::is_null) && ty == "TOKEN" {
        return Err(user(format!("Lambda Authorizer '{id}' of type TOKEN, must have 'IdentitySource' of type string defined.")));
    }
    if src.is_some_and(|s| !s.is_null() && !s.is_string()) {
        return Err(user(format!("Lambda Authorizer '{id}' contains an invalid 'IdentitySource', it must be a comma-separated string.")));
    }
    let validation = p
        .get("IdentityValidationExpression")
        .filter(|v| super::truthy(Some(v)));
    if ty == "REQUEST" && validation.is_some() {
        return Err(user(format!("Lambda Authorizer '{id}' has 'IdentityValidationExpression' property defined, but validation is only supported on TOKEN type authorizers.")));
    }
    let mut sources = Vec::new();
    if let Some(s) = src.and_then(Value::as_str).filter(|s| !s.is_empty()) {
        for x in s.split(',') {
            let x = x.trim();
            if !authorizer::validate_identity_source(x, API) {
                return Err(user(format!(
                    "Lambda Authorizer {id} does not contain valid identity sources."
                )));
            }
            sources.push(x.to_string());
        }
    }
    let name = p.get("Name").map(super::py_str).unwrap_or_default();
    let a = LambdaAuthorizer::new(
        &name,
        &ty.to_lowercase(),
        &function,
        &sources,
        PAYLOAD_V1,
        p.get("IdentityValidationExpression").map(super::py_str),
        false,
    )?;
    let api = p.get("RestApiId").map(super::py_str).unwrap_or_default();
    c.add_authorizers(&api, vec![(id.to_string(), a)]);
    Ok(())
}

/// `LambdaAuthorizerV2Validator.validate` + `_extract_cfn_gateway_v2_authorizer`.
fn cfn_authorizer_v2(
    c: &mut Collector,
    id: &str,
    p: &Map<String, Value>,
) -> Result<(), LocalError> {
    let ty = p
        .get("AuthorizerType")
        .map(super::py_str)
        .unwrap_or_default();
    common_authorizer_props(id, p, "AuthorizerType", "ApiId")?;
    if ty != "REQUEST" {
        tracing::warn!("Authorizer '{id}' with type '{ty}' is currently not supported. Only Lambda Authorizers of type REQUEST are supported for API Gateway V2.");
        return Ok(());
    }
    if !super::truthy(p.get("AuthorizerUri")) {
        return Err(user(format!("Authorizer '{id}' is missing the 'AuthorizerUri' property, a valid Lambda ARN must be provided.")));
    }
    let Some(function) = lambda_function_name(p.get("AuthorizerUri")) else {
        tracing::warn!("Was not able to resolve Lambda function ARN for Authorizer '{id}'. Double check the ARN format, or use more simple intrinsics.");
        return Ok(());
    };
    let Some(Value::Array(sources)) = p.get("IdentitySource") else {
        return Err(user(format!(
            "Lambda Authorizer '{id}' must have 'IdentitySource' of type list defined."
        )));
    };
    let sources: Vec<String> = sources.iter().map(super::py_str).collect();
    for s in &sources {
        if !authorizer::validate_identity_source(s, HTTP) {
            return Err(user(format!(
                "Lambda Authorizer {id} does not contain valid identity sources."
            )));
        }
    }
    let payload = p
        .get("AuthorizerPayloadFormatVersion")
        .filter(|v| !v.is_null());
    let payload_s = payload.map(super::py_str);
    if payload.is_some() && !matches!(payload_s.as_deref(), Some(PAYLOAD_V1) | Some(PAYLOAD_V2)) {
        return Err(user(format!("Lambda Authorizer '{id}' contains an invalid 'AuthorizerPayloadFormatVersion', it must be set to '1.0' or '2.0'")));
    }
    let simple = super::truthy(p.get("EnableSimpleResponses"));
    if payload_s.as_deref() == Some(PAYLOAD_V1) && simple {
        return Err(user(format!("'EnableSimpleResponses' is only supported for '2.0' payload format versions for Lambda Authorizer '{id}'.")));
    }
    let name = p.get("Name").map(super::py_str).unwrap_or_default();
    let a = LambdaAuthorizer::new(
        &name,
        "request",
        &function,
        &sources,
        payload_s.as_deref().unwrap_or(PAYLOAD_V2),
        None,
        simple,
    )?;
    let api = p.get("ApiId").map(super::py_str).unwrap_or_default();
    c.add_authorizers(&api, vec![(id.to_string(), a)]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stack(t: Value) -> Stack {
        Stack {
            parent_stack_path: String::new(),
            name: String::new(),
            location: String::new(),
            parameters: Map::new(),
            template: t,
            metadata: Map::new(),
            original_template: None,
        }
    }

    fn api(t: Value) -> Api {
        collect_api(&[stack(t)], Path::new("."), false).unwrap()
    }

    #[test]
    fn function_events_and_implicit_api() {
        let a = api(json!({
            "Globals": {"Api": {"Cors": "'*'", "BinaryMediaTypes": ["image~1png"]}},
            "Resources": {
                "Fn": {"Type": "AWS::Serverless::Function", "Properties": {"Events": {
                    "A": {"Type": "Api", "Properties": {"Path": "/hello", "Method": "get"}},
                    "B": {"Type": "Api", "Properties": {"Path": "/hello", "Method": "post"}},
                    "C": {"Type": "Api", "Properties": {"Path": "/any", "Method": "any"}}
                }}}
            }
        }));
        assert_eq!(a.stage_name.as_deref(), Some("Prod"));
        assert_eq!(a.binary_media_types, vec!["image/png".to_string()]);
        assert_eq!(a.cors.as_ref().unwrap().allow_origin.as_deref(), Some("*"));
        let hello = a.routes.iter().find(|r| r.path == "/hello").unwrap();
        assert_eq!(hello.methods, vec!["GET", "POST", "OPTIONS"]);
        let any = a.routes.iter().find(|r| r.path == "/any").unwrap();
        assert_eq!(any.methods.len(), 7);
    }

    #[test]
    fn swagger_body_routes_and_authorizers() {
        let a = api(json!({"Resources": {
            "MyApi": {"Type": "AWS::Serverless::Api", "Properties": {"StageName": "dev", "DefinitionBody": {
                "openapi": "3.0",
                "security": [{"Auth": []}],
                "components": {"securitySchemes": {"Auth": {"type": "apiKey", "in": "header", "name": "Authorization",
                    "x-amazon-apigateway-authorizer": {"type": "token", "authorizerUri": {"Fn::Sub": "arn:aws:apigateway:${AWS::Region}:lambda:path/2015-03-31/functions/${AuthFn.Arn}/invocations"}}}}},
                "paths": {"/p/{id}": {"get": {"x-amazon-apigateway-integration": {"type": "aws_proxy", "uri": "arn:aws:apigateway:us-east-1:lambda:path/2015-03-31/functions/arn:aws:lambda:us-east-1:123456789012:function:Fn/invocations"}},
                                      "post": {"x-amazon-apigateway-integration": {"type": "mock"}}}}
            }}}
        }}));
        assert_eq!(a.stage_name.as_deref(), Some("dev"));
        assert_eq!(a.routes.len(), 1);
        let r = &a.routes[0];
        assert_eq!(
            (r.path.as_str(), r.function_name.as_deref()),
            ("/p/{id}", Some("Fn"))
        );
        assert_eq!(r.authorizer.as_ref().unwrap().lambda_name, "AuthFn");
    }

    #[test]
    fn cfn_v2_routes() {
        let a = api(json!({"Resources": {
            "Api": {"Type": "AWS::ApiGatewayV2::Api", "Properties": {"ProtocolType": "HTTP"}},
            "Integ": {"Type": "AWS::ApiGatewayV2::Integration", "Properties": {"PayloadFormatVersion": "1.0",
                "IntegrationUri": "arn:aws:lambda:us-east-1:123456789012:function:MyFn"}},
            "Route": {"Type": "AWS::ApiGatewayV2::Route", "Properties": {"ApiId": "Api", "RouteKey": "GET /x", "Target": "integrations/Integ"}},
            "Stage": {"Type": "AWS::ApiGatewayV2::Stage", "Properties": {"ApiId": "Api", "StageName": "s1"}}
        }}));
        assert_eq!(a.routes.len(), 1);
        assert_eq!(a.routes[0].function_name.as_deref(), Some("MyFn"));
        assert_eq!(a.routes[0].payload_format_version.as_deref(), Some("1.0"));
        assert_eq!(a.stage_name.as_deref(), Some("s1"));
    }

    #[test]
    fn lambda_uris() {
        let f = |s: Value| lambda_function_name(Some(&s));
        assert_eq!(
            f(json!("arn:aws:lambda:us-east-1:123:function:Fn:live")),
            Some("Fn".into())
        );
        assert_eq!(
            f(
                json!({"Fn::Sub": "arn:${AWS::Partition}:apigateway:x:lambda:path/functions/${Fn.Arn}/invocations"})
            ),
            Some("Fn".into())
        );
        assert_eq!(
            f(json!(
                "arn:aws:lambda:us-east-1:123:function:${stageVariables.fn}"
            )),
            None
        );
        assert_eq!(f(json!("https://example.com")), None);
    }

    #[test]
    fn cors_props_must_be_quoted() {
        assert!(extract_cors(Some(&json!({"AllowOrigin": "*"}))).is_err());
        let c = extract_cors(Some(
            &json!({"AllowOrigin": "'*'", "AllowMethods": "'GET,post'"}),
        ))
        .unwrap()
        .unwrap();
        assert_eq!(c.allow_methods.as_deref(), Some("GET,OPTIONS,POST"));
        let c = extract_cors_http(Some(
            &json!({"AllowOrigins": ["a", "b"], "MaxAge": 5, "AllowCredentials": true}),
        ))
        .unwrap()
        .unwrap();
        assert_eq!(c.allow_origin.as_deref(), Some("a,b"));
        assert_eq!(c.max_age, Some(json!(5)));
        assert_eq!(c.allow_credentials.as_deref(), Some("true"));
    }
}
