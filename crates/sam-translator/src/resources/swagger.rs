//! `SwaggerEditor` (upstream `swagger/swagger.py`, with the REST parts of
//! `open_api/base_editor.py`), over [`Py`] values so the edited body keeps upstream's
//! py27hash provenance (it is hashed into Deployment logical ids).
//!
//! Public integration API for other event sources (StateMachine `Api` events):
//! [`SwaggerEditor::new`], [`SwaggerEditor::has_integration`],
//! [`SwaggerEditor::add_lambda_integration`],
//! [`SwaggerEditor::add_state_machine_integration`], [`SwaggerEditor::swagger`]; the
//! auth step is `api_event::add_auth_to_swagger`, and `api_body::{load, store}` read and
//! write an API's properties in the SAM template.

use regex::Regex;

use crate::error::{Cause, Error, TResult};
use crate::resources::pyval::{
    fn_sub, is_intrinsic, is_no_value, make_conditional, py27, ref_, Py, PyDict,
};

pub const X_APIGW_INTEGRATION: &str = "x-amazon-apigateway-integration";
const X_ANY_METHOD: &str = "x-amazon-apigateway-any-method";
const ALL_HTTP_METHODS: &[&str] = &["OPTIONS", "GET", "HEAD", "POST", "PUT", "DELETE", "PATCH"];
const OPTIONS_METHOD: &str = "options";
const X_APIGW_BINARY_MEDIA_TYPES: &str = "x-amazon-apigateway-binary-media-types";
const X_APIGW_GATEWAY_RESPONSES: &str = "x-amazon-apigateway-gateway-responses";
const X_APIGW_POLICY: &str = "x-amazon-apigateway-policy";
const X_APIGW_REQUEST_VALIDATORS: &str = "x-amazon-apigateway-request-validators";
const X_APIGW_REQUEST_VALIDATOR: &str = "x-amazon-apigateway-request-validator";
const X_ENDPOINT_CONFIG: &str = "x-amazon-apigateway-endpoint-configuration";
const CACHE_KEY_PARAMETERS: &str = "cacheKeyParameters";
const SECURITY_DEFINITIONS: &str = "securityDefinitions";
const EXCLUDED_PATHS_FIELDS: &[&str] = &["summary", "description", "parameters"];
pub const OPENAPI_VERSION_3_REGEX: &str = r"\A3(\.\d)(\.\d)?$";
pub const OPENAPI_VERSIONS_SUPPORTED_REGEX: &str = r"\A[2-3](\.\d)(\.\d)?$";

pub fn doc_err(msg: impl AsRef<str>) -> Error {
    Error::document(Cause::invalid_template(msg.as_ref()))
}

/// `safe_compare_regex_with_string(regex, data)`: `re.match(regex, str(data))`.
pub fn regex_matches(regex: &str, data: &Py) -> bool {
    let s = match data {
        Py::Str { s, .. } => s.clone(),
        other => other.repr(),
    };
    // Python's `$` also matches before a trailing newline.
    let re = Regex::new(&regex.replace('$', r"\n?\z")).expect("static regex");
    re.is_match(&s)
}

/// `BaseEditor.get_conditional_contents`.
pub fn conditional_contents(item: &Py) -> TResult<Vec<&Py>> {
    if let Some(d) = item.as_dict() {
        if let Some(params) = d.get("Fn::If") {
            let Py::List(l) = params else {
                return Err(doc_err("Value of Fn::If must be a list."));
            };
            return Ok(l.iter().skip(1).filter(|c| !is_no_value(c)).collect());
        }
    }
    Ok(vec![item])
}

pub fn conditional_contents_mut(item: &mut Py) -> TResult<Vec<&mut Py>> {
    if item.as_dict().is_some_and(|d| d.contains_key("Fn::If")) {
        let params = item.as_dict_mut().unwrap().get_mut("Fn::If").unwrap();
        let Py::List(l) = params else {
            return Err(doc_err("Value of Fn::If must be a list."));
        };
        return Ok(l.iter_mut().skip(1).filter(|c| !is_no_value(c)).collect());
    }
    Ok(vec![item])
}

fn validate_path_item_is_dict(item: &Py, path: &str) -> TResult<()> {
    validate_is_dict(
        item,
        &format!("Value of '{path}' path must be a dictionary according to Swagger spec."),
    )
}

fn validate_method_definition_is_dict(def: &Py, path: &str, method: &str) -> TResult<()> {
    validate_is_dict(
        def,
        &format!("Definition of method '{method}' for path '{path}' should be a map."),
    )
}

pub fn validate_is_dict(v: &Py, msg: &str) -> TResult<()> {
    if v.is_dict() {
        Ok(())
    } else {
        Err(doc_err(msg))
    }
}

/// `_normalize_method_name`.
pub fn normalize_method(method: &Py) -> Py {
    match method {
        Py::Str { s, uni } if !s.is_empty() => {
            let lower = s.to_lowercase();
            if lower == "any" {
                Py::s(X_ANY_METHOD)
            } else {
                Py::Str {
                    s: lower,
                    uni: *uni,
                }
            }
        }
        other => other.clone(),
    }
}

fn method_definition_has_integration(def: &Py) -> bool {
    def.get(X_APIGW_INTEGRATION).is_some_and(Py::truthy)
}

/// `get_path_without_trailing_slash`.
pub fn path_without_trailing_slash(path: &Py) -> Py {
    let re = Regex::new(r"\{([a-zA-Z0-9._-]+|[a-zA-Z0-9._-]+\+|proxy\+)\}").unwrap();
    let s = path.as_str().unwrap_or_default();
    Py::Str {
        s: re.replace_all(s, "*").into_owned(),
        uni: path.is_uni(),
    }
}

/// `get_validator_name`.
fn validator_name(body: bool, params: bool) -> &'static str {
    match (body, params) {
        (true, true) => "body-and-params",
        (true, false) => "body-only",
        (false, true) => "params-only",
        (false, false) => "no-validation",
    }
}

/// An authorizer as `set_path_default_authorizer` sees it (only its scopes are read).
pub struct AuthorizerScopes {
    pub name: Py,
    pub authorization_scopes: Py,
}

/// What `add_cors` raises: a bare `InvalidTemplateException` the caller rewraps.
pub struct CorsError(pub String);

pub struct SwaggerEditor {
    doc: PyDict,
    security_definitions: Py,
    gateway_responses: Py,
    resource_policy: Py,
    definitions: Py,
}

impl SwaggerEditor {
    /// `SwaggerEditor.is_valid`.
    pub fn is_valid(data: Option<&Py>) -> bool {
        let Some(d) = data.filter(|d| d.truthy()).and_then(Py::as_dict) else {
            return false;
        };
        if !d.get("paths").is_some_and(Py::is_dict) {
            return false;
        }
        if d.get("swagger").is_some_and(Py::truthy) {
            return true;
        }
        match d.get("openapi").filter(|v| v.truthy()) {
            Some(v) => regex_matches(OPENAPI_VERSION_3_REGEX, v),
            None => false,
        }
    }

    pub fn gen_skeleton() -> Py {
        let mut info = PyDict::py27();
        info.set("version", Py::s("1.0"));
        info.set("title", ref_(Py::s("AWS::StackName")));
        let mut s = PyDict::py27();
        s.set("swagger", Py::s("2.0"));
        s.set("info", Py::Dict(info));
        s.set("paths", Py::Dict(PyDict::py27()));
        Py::Dict(s)
    }

    pub fn new(doc: Option<&Py>) -> TResult<Self> {
        if !Self::is_valid(doc) {
            return Err(doc_err(
                "Invalid Swagger document or the Swagger document is not explicitly defined in 'DefinitionBody'.",
            ));
        }
        let doc = doc.unwrap().deepcopy();
        let Py::Dict(doc) = doc else { unreachable!() };
        let or_new = |k: &str| match doc.get(k) {
            Some(v) if v.truthy() => v.clone(),
            _ => Py::Dict(PyDict::py27()),
        };
        let ed = SwaggerEditor {
            security_definitions: or_new(SECURITY_DEFINITIONS),
            gateway_responses: or_new(X_APIGW_GATEWAY_RESPONSES),
            resource_policy: or_new(X_APIGW_POLICY),
            definitions: doc
                .get("definitions")
                .cloned()
                .unwrap_or_else(|| Py::Dict(PyDict::py27())),
            doc,
        };
        for (path, item) in ed.paths().iter() {
            for pi in conditional_contents(item)? {
                validate_path_item_is_dict(pi, &path)?;
            }
        }
        Ok(ed)
    }

    pub fn paths(&self) -> &PyDict {
        self.doc.get("paths").and_then(Py::as_dict).unwrap()
    }
    fn paths_mut(&mut self) -> &mut PyDict {
        self.doc.get_mut("paths").and_then(Py::as_dict_mut).unwrap()
    }
    pub fn doc(&self) -> &PyDict {
        &self.doc
    }
    pub fn doc_mut(&mut self) -> &mut PyDict {
        &mut self.doc
    }

    /// `iter_on_path`.
    pub fn iter_on_path(&self) -> Vec<String> {
        self.paths().keys()
    }

    /// The path key as a Python string (keeps `Py27UniStr`).
    pub fn path_key(&self, path: &str) -> Py {
        self.paths().key_py(path)
    }

    /// `make_path_conditional`.
    pub fn make_path_conditional(&mut self, path: &str, condition: Py) {
        let paths = self.paths_mut();
        let cur = paths.get(path).cloned().unwrap_or(Py::None);
        *paths.get_mut(path).unwrap() = make_conditional(condition, cur);
    }

    /// `has_path`.
    pub fn has_path(&self, path: &str, method: Option<&Py>) -> TResult<bool> {
        let Some(item) = self.paths().get(path) else {
            return Ok(false);
        };
        if let Some(m) = method.map(normalize_method).filter(Py::truthy) {
            let m = m.as_str().unwrap_or_default();
            for pi in conditional_contents(item)? {
                if !pi.as_dict().is_some_and(|d| d.contains_key(m)) {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// `has_integration`.
    pub fn has_integration(&self, path: &str, method: &Py) -> TResult<bool> {
        let method = normalize_method(method);
        if !self.has_path(path, Some(&method))? {
            return Ok(false);
        }
        let m = method.as_str().unwrap_or_default();
        for pi in conditional_contents(self.paths().get(path).unwrap())? {
            validate_path_item_is_dict(pi, path)?;
            let Some(def) = pi.get(m).filter(|d| d.is_dict()) else {
                return Ok(false);
            };
            let mut has = false;
            for d in conditional_contents(def)? {
                validate_method_definition_is_dict(d, path, m)?;
                if method_definition_has_integration(d) {
                    has = true;
                    break;
                }
            }
            if !has {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// `add_path(path, method)`; `path` keeps its string kind.
    pub fn add_path(&mut self, path: &Py, method: &Py) -> TResult<()> {
        let method = normalize_method(method);
        let p = path.as_str().unwrap_or_default().to_owned();
        let paths = self.paths_mut();
        if !paths.contains_key(&p) {
            paths.set_py_key(path, Py::Dict(PyDict::py27()));
        }
        let item = paths.get_mut(&p).unwrap();
        if !item.is_dict() {
            return Err(doc_err(format!(
                "Value of '{p}' path must be a dictionary according to Swagger spec."
            )));
        }
        for pi in conditional_contents_mut(item)? {
            if let Some(d) = pi.as_dict_mut() {
                let m = method.as_str().unwrap_or_default();
                if !d.contains_key(m) {
                    d.set_py_key(&method, Py::Dict(PyDict::py27()));
                }
            }
        }
        Ok(())
    }

    /// The method definitions under `path` / `method` (`iter_on_method_definitions_for_path_at_method`).
    fn for_each_method_definition(
        &mut self,
        path: &str,
        method_name: &Py,
        skip_without_integration: bool,
        mut f: impl FnMut(&mut PyDict, &mut EditorParts) -> TResult<()>,
    ) -> TResult<()> {
        let norm = normalize_method(method_name);
        let m = norm.as_str().unwrap_or_default().to_owned();
        let shown = method_name.as_str().unwrap_or_default().to_owned();
        let mut parts = EditorParts {
            security_definitions: std::mem::replace(&mut self.security_definitions, Py::None),
            doc_extra: Vec::new(),
        };
        let result = (|| -> TResult<()> {
            let paths = self.doc.get_mut("paths").and_then(Py::as_dict_mut).unwrap();
            let Some(item) = paths.get_mut(path) else {
                // `get_conditional_contents(None)` yields [None]: not a dict.
                return Err(doc_err(format!(
                    "Value of '{path}' path must be a dictionary according to Swagger spec."
                )));
            };
            for pi in conditional_contents_mut(item)? {
                validate_path_item_is_dict(pi, path)?;
                let pi = pi.as_dict_mut().unwrap();
                let mut none = Py::None;
                let def = match pi.get_mut(&m) {
                    Some(d) => d,
                    None => &mut none,
                };
                for d in conditional_contents_mut(def)? {
                    validate_method_definition_is_dict(d, path, &shown)?;
                    if skip_without_integration && !method_definition_has_integration(d) {
                        continue;
                    }
                    f(d.as_dict_mut().unwrap(), &mut parts)?;
                }
            }
            Ok(())
        })();
        self.security_definitions = parts.security_definitions;
        for (k, v) in parts.doc_extra {
            self.doc.set(k, v);
        }
        result
    }

    /// `add_lambda_integration`.
    #[allow(clippy::too_many_arguments)]
    pub fn add_lambda_integration(
        &mut self,
        path: &Py,
        method: &Py,
        integration_uri: Py,
        method_auth: &Py,
        api_auth: &Py,
        condition: Option<Py>,
        invoke_mode: Option<&Py>,
        partition: &str,
    ) -> TResult<()> {
        let method = normalize_method(method);
        let p = path.as_str().unwrap_or_default().to_owned();
        let m = method.as_str().unwrap_or_default().to_owned();
        if self.has_integration(&p, &method)? {
            return Err(doc_err(format!(
                "Lambda integration already exists on Path={p}, Method={m}"
            )));
        }
        self.add_path(path, &method)?;
        let uri = match &condition {
            Some(c) => make_conditional(c.clone(), integration_uri),
            None => integration_uri,
        };
        let get = |d: &Py, k: &str| d.get(k).cloned();
        let iam = method_auth.get("Authorizer").and_then(Py::as_str) == Some("AWS_IAM")
            || (api_auth.get("DefaultAuthorizer").and_then(Py::as_str) == Some("AWS_IAM")
                && !method_auth.truthy());
        let credentials = if iam {
            let invoke_role = |auth: &Py| {
                let r = get(auth, "InvokeRole").filter(Py::truthy);
                match r {
                    None if auth.as_dict().is_some_and(|d| d.contains_key("InvokeRole")) => {
                        Some(Py::s("NONE"))
                    }
                    r => r,
                }
            };
            let role = invoke_role(method_auth).or_else(|| invoke_role(api_auth));
            let c = match role {
                Some(r) if r.as_str() != Some("CALLER_CREDENTIALS") => r,
                _ => Py::s(format!("arn:{partition}:iam::*:user/*")),
            };
            (c.truthy() && c.as_str() != Some("NONE")).then_some(c)
        } else {
            None
        };
        let paths = self.paths_mut();
        for pi in conditional_contents_mut(paths.get_mut(&p).unwrap())? {
            validate_path_item_is_dict(pi, &p)?;
            let pi = pi.as_dict_mut().unwrap();
            let md = pi.get_mut(&m).and_then(Py::as_dict_mut).unwrap();
            let mut integ = PyDict::py27();
            integ.set("type", Py::s("aws_proxy"));
            integ.set("httpMethod", Py::s("POST"));
            integ.set("uri", uri.clone());
            if invoke_mode.and_then(Py::as_str) == Some("RESPONSE_STREAM") {
                integ.set("responseTransferMode", Py::s("STREAM"));
            }
            if let Some(c) = &credentials {
                integ.set("credentials", c.clone());
            }
            md.set(X_APIGW_INTEGRATION, Py::Dict(integ));
            if !md.contains_key("responses") {
                md.set("responses", Py::Dict(PyDict::py27()));
            }
            if let Some(c) = &condition {
                let cur = pi.get(&m).cloned().unwrap();
                *pi.get_mut(&m).unwrap() = make_conditional(c.clone(), cur);
            }
        }
        Ok(())
    }

    /// `add_state_machine_integration`.
    pub fn add_state_machine_integration(
        &mut self,
        path: &Py,
        method: &Py,
        integration_uri: Py,
        credentials: Py,
        request_templates: Option<Py>,
        condition: Option<Py>,
    ) -> TResult<()> {
        let method = normalize_method(method);
        let p = path.as_str().unwrap_or_default().to_owned();
        let m = method.as_str().unwrap_or_default().to_owned();
        if self.has_integration(&p, &method)? {
            return Err(doc_err(format!(
                "Integration already exists on Path={p}, Method={m}"
            )));
        }
        self.add_path(path, &method)?;
        let uri = match &condition {
            Some(c) => make_conditional(c.clone(), integration_uri),
            None => integration_uri,
        };
        let paths = self.paths_mut();
        for pi in conditional_contents_mut(paths.get_mut(&p).unwrap())? {
            validate_path_item_is_dict(pi, &p)?;
            let pi = pi.as_dict_mut().unwrap();
            let md = pi.get_mut(&m).and_then(Py::as_dict_mut).unwrap();
            let status = |c: &str| py27(vec![("statusCode", Py::s(c))]);
            let mut responses = PyDict::py27();
            responses.set("200", status("200"));
            responses.set("400", status("400"));
            let mut defaults = PyDict::py27();
            defaults.set("200", py27(vec![("description", Py::s("OK"))]));
            defaults.set("400", py27(vec![("description", Py::s("Bad Request"))]));
            let mut integ = PyDict::py27();
            integ.set("type", Py::s("aws"));
            integ.set("httpMethod", Py::s("POST"));
            integ.set("uri", uri.clone());
            integ.set("responses", Py::Dict(responses));
            integ.set("credentials", credentials.clone());
            if let Some(t) = request_templates.as_ref().filter(|t| t.truthy()) {
                integ.set("requestTemplates", t.clone());
            }
            md.set(X_APIGW_INTEGRATION, Py::Dict(integ));
            if !md.contains_key("responses") {
                md.set("responses", Py::Dict(defaults));
            }
            if let Some(c) = &condition {
                let cur = pi.get(&m).cloned().unwrap();
                *pi.get_mut(&m).unwrap() = make_conditional(c.clone(), cur);
            }
        }
        Ok(())
    }

    /// `add_timeout_to_method`.
    pub fn add_timeout_to_method(&mut self, path: &str, method: &Py, timeout: &Py) -> TResult<()> {
        self.for_each_method_definition(path, method, true, |d, _| {
            if let Some(i) = d.get_mut(X_APIGW_INTEGRATION).and_then(Py::as_dict_mut) {
                i.set("timeoutInMillis", timeout.clone());
            }
            Ok(())
        })
    }

    /// `iter_on_all_methods_for_path` applied to `f(method_name, definition)`.
    fn for_each_method_in_path(
        &mut self,
        path: &str,
        mut f: impl FnMut(&str, &mut PyDict, &mut EditorParts) -> TResult<()>,
    ) -> TResult<()> {
        let mut parts = EditorParts {
            security_definitions: std::mem::replace(&mut self.security_definitions, Py::None),
            doc_extra: Vec::new(),
        };
        let result = (|| -> TResult<()> {
            let paths = self.doc.get_mut("paths").and_then(Py::as_dict_mut).unwrap();
            let Some(item) = paths.get_mut(path) else {
                return Err(doc_err(format!(
                    "Value of '{path}' path must be a dictionary according to Swagger spec."
                )));
            };
            for pi in conditional_contents_mut(item)? {
                validate_path_item_is_dict(pi, path)?;
                let pi = pi.as_dict_mut().unwrap();
                for name in pi.keys() {
                    if EXCLUDED_PATHS_FIELDS.contains(&name.as_str()) {
                        continue;
                    }
                    let m = pi.get_mut(&name).unwrap();
                    for d in conditional_contents_mut(m)? {
                        validate_method_definition_is_dict(d, path, &name)?;
                        if !method_definition_has_integration(d) {
                            continue;
                        }
                        let norm = normalize_method(&Py::s(name.clone()));
                        f(norm.as_str().unwrap(), d.as_dict_mut().unwrap(), &mut parts)?;
                    }
                }
            }
            Ok(())
        })();
        self.security_definitions = parts.security_definitions;
        for (k, v) in parts.doc_extra {
            self.doc.set(k, v);
        }
        result
    }

    /// `add_cors`.
    #[allow(clippy::too_many_arguments)]
    pub fn add_cors(
        &mut self,
        path: &str,
        allowed_origins: &Py,
        allowed_headers: &Py,
        allowed_methods: &Py,
        max_age: &Py,
        allow_credentials: &Py,
    ) -> TResult<Result<(), CorsError>> {
        let paths = self.paths_mut();
        let item = paths.get_mut(path).unwrap();
        let mut allowed_methods = allowed_methods.clone();
        let mut allow_credentials = allow_credentials.clone();
        for pi in conditional_contents_mut(item)? {
            validate_path_item_is_dict(pi, path)?;
            let pi = pi.as_dict_mut().unwrap();
            if pi.contains_key(OPTIONS_METHOD) {
                continue;
            }
            if !allowed_origins.truthy() {
                return Ok(Err(CorsError(
                    "Invalid input. Value for AllowedOrigins is required".into(),
                )));
            }
            if !allowed_methods.truthy() {
                allowed_methods = Py::s(format!("'{}'", cors_allowed_methods(pi)));
            }
            if allow_credentials != Py::Bool(true) {
                allow_credentials = Py::Bool(false);
            }
            pi.set(
                OPTIONS_METHOD,
                options_response_for_cors(
                    allowed_origins,
                    allowed_headers,
                    &allowed_methods,
                    max_age,
                    &allow_credentials,
                ),
            );
        }
        Ok(Ok(()))
    }

    /// `add_binary_media_types`.
    pub fn add_binary_media_types(&mut self, bmt: &Py) {
        fn rr(v: &Py) -> Py {
            match v {
                Py::Dict(d) => {
                    let mut out = PyDict::py27();
                    for (k, x) in d.iter() {
                        out.insert_key(&k.replace("~1", "/"), true, rr(x));
                    }
                    Py::Dict(out)
                }
                Py::List(l) => Py::List(l.iter().map(rr).collect()),
                Py::Str { s, .. } => Py::u(s.replace("~1", "/")),
                other => other.clone(),
            }
        }
        self.doc.set(X_APIGW_BINARY_MEDIA_TYPES, rr(bmt));
    }

    /// `add_authorizers_security_definitions`.
    pub fn add_authorizers_security_definitions(
        &mut self,
        authorizers: Vec<(Py, Py)>,
    ) -> TResult<()> {
        if !self.security_definitions.truthy() {
            self.security_definitions = Py::Dict(PyDict::py27());
        }
        let Some(sd) = self.security_definitions.as_dict_mut() else {
            return Err(Error::Cause(Cause::invalid_template(
                "securityDefinitions must be a dictionary.",
            )));
        };
        for (name, swagger) in authorizers {
            sd.set_py_key(&name, swagger);
        }
        Ok(())
    }

    /// `add_apikey_security_definition`.
    pub fn add_apikey_security_definition(&mut self) -> TResult<()> {
        add_apikey_security_definition(&mut self.security_definitions)
    }

    /// `set_path_default_authorizer`.
    pub fn set_path_default_authorizer(
        &mut self,
        path: &str,
        default_authorizer: &Py,
        authorizers: &[AuthorizerScopes],
        add_default_auth_to_preflight: bool,
    ) -> TResult<()> {
        let da = default_authorizer.as_str().unwrap_or_default().to_owned();
        let mut names: Vec<String> = vec!["AWS_IAM".into()];
        names.extend(
            authorizers
                .iter()
                .map(|a| a.name.as_str().unwrap_or_default().to_owned()),
        );
        self.for_each_method_in_path(path, |method_name, def, parts| {
            if !(add_default_auth_to_preflight || method_name != "options") {
                return Ok(());
            }
            let existing = def.get("security").cloned().unwrap_or(Py::List(vec![]));
            let Py::List(existing) = existing else {
                return Err(doc_err(format!(
                    "Type of security for path {path} method {method_name} must be a list"
                )));
            };
            let mut non_auth = Vec::new();
            let mut auth = Vec::new();
            for s in existing {
                let Some(sd) = s.as_dict() else {
                    return Err(doc_err(format!(
                        "{} in Security for path {path} method {method_name} is not a valid dictionary.",
                        py_str(&s)
                    )));
                };
                if sd.keys().iter().any(|k| names.contains(k)) {
                    auth.push(s);
                } else {
                    non_auth.push(s);
                }
            }
            let none_idx = non_auth.iter().position(|s| {
                s.as_dict()
                    .is_some_and(|d| d.keys().iter().any(|k| k == "NONE"))
            });
            let authorizer_security = if let Some(i) = none_idx {
                non_auth.remove(i);
                vec![]
            } else if !auth.is_empty() {
                auth
            } else {
                let scopes = authorizers
                    .iter()
                    .find(|a| a.name.as_str() == Some(da.as_str()))
                    .map(|a| a.authorization_scopes.clone())
                    .filter(|s| *s != Py::None)
                    .unwrap_or(Py::List(vec![]));
                let mut sd = PyDict::py27();
                sd.set_py_key(default_authorizer, scopes);
                vec![Py::Dict(sd)]
            };
            let security: Vec<Py> = non_auth.into_iter().chain(authorizer_security).collect();
            if !security.is_empty() {
                let first_iam = security[0]
                    .as_dict()
                    .is_some_and(|d| d.contains_key("AWS_IAM"));
                def.set("security", Py::List(security));
                if first_iam {
                    add_awsiam_security_definition(&mut parts.security_definitions);
                }
            }
            Ok(())
        })
    }

    /// `set_path_default_apikey_required`.
    pub fn set_path_default_apikey_required(
        &mut self,
        path: &str,
        required_options_api_key: bool,
    ) -> TResult<()> {
        self.for_each_method_in_path(path, |method_name, def, _| {
            let existing_v = def.get("security").cloned().unwrap_or(Py::List(vec![]));
            let Py::List(existing) = existing_v.clone() else {
                return Err(doc_err(format!(
                    "Type of security for path {path} method {method_name} must be a list"
                )));
            };
            let mut non_key = Vec::new();
            let mut key = Vec::new();
            for s in existing {
                let Some(sd) = s.as_dict() else {
                    return Err(doc_err(format!(
                        "{} in Security for path {path} method {method_name} is not a valid dictionary.",
                        py_str(&s)
                    )));
                };
                if sd
                    .keys()
                    .iter()
                    .any(|k| k == "api_key" || k == "api_key_false")
                {
                    key.push(s);
                } else {
                    non_key.push(s);
                }
            }
            let false_idx = key.iter().position(|s| {
                s.as_dict()
                    .is_some_and(|d| d.keys().iter().any(|k| k == "api_key_false"))
            });
            let apikey_security = if let Some(i) = false_idx {
                key.remove(i);
                vec![]
            } else {
                vec![py27(vec![("api_key", Py::List(vec![]))])]
            };
            let mut security: Vec<Py> = non_key.iter().cloned().chain(apikey_security).collect();
            if method_name == "options" && !required_options_api_key {
                security = non_key;
            }
            let security = Py::List(security);
            if security != existing_v {
                def.set("security", security);
            }
            Ok(())
        })
    }

    /// `add_auth_to_method`.
    pub fn add_auth_to_method(
        &mut self,
        path: &str,
        method: &Py,
        auth: &Py,
        api: &Py,
    ) -> TResult<()> {
        let method_authorizer = auth.get("Authorizer").filter(|v| v.truthy()).cloned();
        let method_scopes = auth.get("AuthorizationScopes").cloned();
        let authorizers = api
            .get("Auth")
            .filter(|a| a.truthy())
            .and_then(|a| a.get("Authorizers"))
            .cloned();
        if let Some(ma) = method_authorizer {
            self.set_method_authorizer(
                path,
                method,
                &ma,
                authorizers.as_ref(),
                method_scopes.as_ref(),
            )?;
        }
        if let Some(req) = auth.get("ApiKeyRequired").filter(|v| **v != Py::None) {
            self.set_method_apikey_handling(path, method, req.truthy())?;
        }
        Ok(())
    }

    fn set_method_authorizer(
        &mut self,
        path: &str,
        method: &Py,
        name: &Py,
        authorizers: Option<&Py>,
        method_scopes: Option<&Py>,
    ) -> TResult<()> {
        let n = name.as_str().map(str::to_owned);
        let mshown = method.as_str().unwrap_or_default().to_owned();
        self.for_each_method_definition(path, method, true, |def, parts| {
            let mut sd = PyDict::py27();
            sd.set_py_key(name, Py::List(vec![]));
            let existing = def.get("security").cloned().unwrap_or(Py::List(vec![]));
            let Py::List(existing) = existing else {
                return Err(doc_err(format!(
                    "Type of security for path {path} method {mshown} must be a list"
                )));
            };
            if n.as_deref() != Some("NONE") {
                if let Some(auths) = authorizers.filter(|a| a.truthy()) {
                    let key = n.clone().unwrap_or_default();
                    let a = auths.get(&key).cloned().unwrap_or(Py::Dict(PyDict::py27()));
                    if !a.is_dict() {
                        return Err(doc_err(format!(
                            "Type of authorizer '{key}' must be a dictionary"
                        )));
                    }
                    let mut scopes = a.get("AuthorizationScopes").cloned();
                    if let Some(ms) = method_scopes.filter(|m| **m != Py::None) {
                        scopes = Some(ms.clone());
                    }
                    let defined = auths.get(&key).is_some_and(|v| *v != Py::None);
                    if let Some(s) = scopes.filter(|s| *s != Py::None) {
                        if defined {
                            sd.set_py_key(name, s);
                        }
                    }
                }
            }
            let mut security = existing;
            security.push(Py::Dict(sd));
            let first_iam = security[0]
                .as_dict()
                .is_some_and(|d| d.contains_key("AWS_IAM"));
            def.set("security", Py::List(security));
            if first_iam {
                add_awsiam_security_definition(&mut parts.security_definitions);
            }
            Ok(())
        })
    }

    fn set_method_apikey_handling(
        &mut self,
        path: &str,
        method: &Py,
        required: bool,
    ) -> TResult<()> {
        let mshown = method.as_str().unwrap_or_default().to_owned();
        let mut err = None;
        self.for_each_method_definition(path, method, true, |def, parts| {
            let sec = if required {
                if let Err(e) = add_apikey_security_definition(&mut parts.security_definitions) {
                    err = Some(e);
                }
                py27(vec![("api_key", Py::List(vec![]))])
            } else {
                py27(vec![("api_key_false", Py::List(vec![]))])
            };
            let existing = def.get("security").cloned().unwrap_or(Py::List(vec![]));
            let Py::List(existing) = existing else {
                return Err(doc_err(format!(
                    "Type of security for path {path} method {mshown} must be a list"
                )));
            };
            let mut security = existing;
            security.push(sec);
            def.set("security", Py::List(security));
            Ok(())
        })?;
        err.map_or(Ok(()), Err)
    }

    /// `add_request_validator_to_method`.
    pub fn add_request_validator_to_method(
        &mut self,
        path: &str,
        method: &Py,
        validate_body: bool,
        validate_parameters: bool,
    ) -> TResult<()> {
        let name = validator_name(validate_body, validate_parameters);
        let mut def = PyDict::py27();
        def.set(
            name,
            py27(vec![
                ("validateRequestBody", Py::Bool(validate_body)),
                ("validateRequestParameters", Py::Bool(validate_parameters)),
            ]),
        );
        if !self
            .doc
            .get(X_APIGW_REQUEST_VALIDATORS)
            .is_some_and(Py::truthy)
        {
            self.doc
                .set(X_APIGW_REQUEST_VALIDATORS, Py::Dict(PyDict::py27()));
        }
        let validators = self.doc.get_mut(X_APIGW_REQUEST_VALIDATORS).unwrap();
        if !validators.get(name).is_some_and(Py::truthy) {
            if let Some(v) = validators.as_dict_mut() {
                v.update(&def);
            }
        }
        self.for_each_method_definition(path, method, true, |d, _| {
            d.update(
                &match py27(vec![(X_APIGW_REQUEST_VALIDATOR, Py::s(name))]) {
                    Py::Dict(x) => x,
                    _ => unreachable!(),
                },
            );
            Ok(())
        })
    }

    /// `add_request_model_to_method`.
    pub fn add_request_model_to_method(
        &mut self,
        path: &str,
        method: &Py,
        request_model: &Py,
    ) -> TResult<()> {
        let model_name = request_model
            .get("Model")
            .map(|m| match m {
                Py::Str { s, uni } => Py::Str {
                    s: s.to_lowercase(),
                    uni: *uni,
                },
                other => other.clone(),
            })
            .unwrap_or(Py::None);
        let mn = model_name.as_str().unwrap_or_default().to_owned();
        let required = request_model.get("Required").cloned();
        let is_swagger = self.doc.get("swagger").is_some_and(|v| *v != Py::None);
        let openapi3 = self
            .doc
            .get("openapi")
            .filter(|v| v.truthy())
            .is_some_and(|v| regex_matches(OPENAPI_VERSION_3_REGEX, v));
        self.for_each_method_definition(path, method, true, |def, _| {
            if is_swagger {
                let mut params = match def.get("parameters") {
                    Some(Py::List(l)) => l.clone(),
                    _ => vec![],
                };
                let mut p = PyDict::py27();
                p.set("in", Py::s("body"));
                p.set("name", model_name.clone());
                p.set(
                    "schema",
                    crate::resources::pyval::plain(vec![(
                        "$ref",
                        Py::s(format!("#/definitions/{mn}")),
                    )]),
                );
                if let Some(r) = required.clone().filter(|r| *r != Py::None) {
                    p.set("required", r);
                }
                params.push(Py::Dict(p));
                def.set("parameters", Py::List(params));
            } else if openapi3 {
                use crate::resources::pyval::plain;
                let mut body = match plain(vec![(
                    "content",
                    plain(vec![(
                        "application/json",
                        plain(vec![(
                            "schema",
                            plain(vec![("$ref", Py::s(format!("#/components/schemas/{mn}")))]),
                        )]),
                    )]),
                )]) {
                    Py::Dict(d) => d,
                    _ => unreachable!(),
                };
                if let Some(r) = required.clone().filter(|r| *r != Py::None) {
                    body.set("required", r);
                }
                def.set("requestBody", Py::Dict(body));
            }
            Ok(())
        })
    }

    /// `add_gateway_responses`.
    pub fn add_gateway_responses(&mut self, responses: Vec<(Py, Py)>) {
        if !self.gateway_responses.truthy() {
            self.gateway_responses = Py::Dict(PyDict::py27());
        }
        let gr = self.gateway_responses.as_dict_mut().unwrap();
        for (k, v) in responses {
            gr.set_py_key(&k, v);
        }
    }

    /// `add_models`.
    pub fn add_models(&mut self, models: &PyDict) -> TResult<()> {
        if !self.definitions.truthy() {
            self.definitions = Py::Dict(PyDict::py27());
        }
        for (name, schema) in models.iter() {
            if !schema.get("type").is_some_and(Py::truthy) {
                return Err(doc_err("'Models' schema is missing 'type'."));
            }
            let key = Py::Str {
                s: name.to_lowercase(),
                uni: models.key_is_uni(&name),
            };
            if let Some(d) = self.definitions.as_dict_mut() {
                d.set_py_key(&key, schema.clone());
            }
        }
        Ok(())
    }

    /// `add_resource_policy`.
    pub fn add_resource_policy(&mut self, policy: &Py, path: &Py, stage: &Py) -> TResult<()> {
        if *policy == Py::None {
            return Ok(());
        }
        validate_is_dict(policy, "Resource Policy is not a valid dictionary.")?;
        let g = |k: &str| policy.get(k).cloned().filter(|v| *v != Py::None);
        let p = path.as_str().unwrap_or_default().to_owned();
        if let Some(l) = g("AwsAccountWhitelist") {
            let r = self.method_path_uri_list(&p, stage)?;
            self.add_iam_policy(&l, "Allow", r)?;
        }
        if let Some(l) = g("AwsAccountBlacklist") {
            let r = self.method_path_uri_list(&p, stage)?;
            self.add_iam_policy(&l, "Deny", r)?;
        }
        if let Some(l) = g("IpRangeWhitelist") {
            let r = self.method_path_uri_list(&p, stage)?;
            self.add_ip_policy(&l, "NotIpAddress", r)?;
        }
        if let Some(l) = g("IpRangeBlacklist") {
            let r = self.method_path_uri_list(&p, stage)?;
            self.add_ip_policy(&l, "IpAddress", r)?;
        }
        let resolved = |v: &Option<Py>| match v {
            None => true,
            Some(Py::List(l)) => l.iter().all(|x| x.as_str().is_some()),
            Some(Py::Dict(d)) => d.keys().iter().all(|_| true),
            Some(Py::Str { .. }) => true,
            Some(_) => false,
        };
        let deny_vpc = g("SourceVpcBlacklist");
        if !resolved(&deny_vpc) {
            return Err(doc_err("SourceVpcBlacklist must be a list of strings. Use IntrinsicVpcBlacklist instead for values that use Intrinsic Functions"));
        }
        let r = self.method_path_uri_list(&p, stage)?;
        self.add_vpc_policy(
            deny_vpc.as_ref(),
            g("IntrinsicVpcBlacklist").as_ref(),
            g("IntrinsicVpceBlacklist").as_ref(),
            "StringEquals",
            r.clone(),
        )?;
        let allow_vpc = g("SourceVpcWhitelist");
        if !resolved(&allow_vpc) {
            return Err(doc_err("SourceVpcWhitelist must be a list of strings. Use IntrinsicVpcWhitelist instead for values that use Intrinsic Functions"));
        }
        self.add_vpc_policy(
            allow_vpc.as_ref(),
            g("IntrinsicVpcWhitelist").as_ref(),
            g("IntrinsicVpceWhitelist").as_ref(),
            "StringNotEquals",
            r,
        )?;
        self.doc.set(X_APIGW_POLICY, self.resource_policy.clone());
        Ok(())
    }

    /// `self.resource_policy[...] = ...`. Upstream raises `TypeError` when the body's
    /// existing `x-amazon-apigateway-policy` is not a dict; here it is a document error.
    fn policy_mut(&mut self) -> TResult<&mut PyDict> {
        self.resource_policy
            .as_dict_mut()
            .ok_or_else(|| doc_err(format!("Value of '{X_APIGW_POLICY}' must be a dictionary.")))
    }

    /// `add_custom_statements`.
    pub fn add_custom_statements(&mut self, statements: &Py) -> TResult<()> {
        if *statements != Py::None {
            let rp = self.policy_mut()?;
            rp.set("Version", Py::s("2012-10-17"));
            match rp.get("Statement").filter(|s| **s != Py::None).cloned() {
                None => rp.set("Statement", statements.clone()),
                Some(st) => {
                    let custom = match statements {
                        Py::List(l) => l.clone(),
                        other => vec![other.clone()],
                    };
                    let mut st = match st {
                        Py::List(l) => l,
                        other => vec![other],
                    };
                    for s in custom {
                        if !st.contains(&s) {
                            st.push(s);
                        }
                    }
                    rp.set("Statement", Py::List(st));
                }
            }
        }
        self.doc.set(X_APIGW_POLICY, self.resource_policy.clone());
        Ok(())
    }

    fn push_statements(&mut self, stmts: Vec<Py>, dedupe: bool) -> TResult<()> {
        let rp = self.policy_mut()?;
        match rp.get("Statement").filter(|s| **s != Py::None).cloned() {
            None => rp.set(
                "Statement",
                if dedupe {
                    Py::List(stmts)
                } else {
                    stmts.into_iter().next().unwrap()
                },
            ),
            Some(st) => {
                let mut st = match st {
                    Py::List(l) => l,
                    other => vec![other],
                };
                for s in stmts {
                    if !dedupe || !st.contains(&s) {
                        st.push(s);
                    }
                }
                rp.set("Statement", Py::List(st));
            }
        }
        Ok(())
    }

    fn add_iam_policy(&mut self, list: &Py, effect: &str, resources: Py) -> TResult<()> {
        if !list.truthy() {
            return Ok(());
        }
        if !matches!(list, Py::Dict(_) | Py::List(_)) {
            return Err(doc_err(format!(
                "Type of '{}' must be a list or dictionary",
                py_str(list)
            )));
        }
        let list = match list {
            Py::List(_) => list.clone(),
            other => Py::List(vec![other.clone()]),
        };
        self.policy_mut()?.set("Version", Py::s("2012-10-17"));
        let st = py27(vec![
            ("Effect", Py::s(effect)),
            ("Action", Py::s("execute-api:Invoke")),
            ("Resource", resources),
            ("Principal", py27(vec![("AWS", list)])),
        ]);
        self.push_statements(vec![st], false)
    }

    fn add_ip_policy(&mut self, list: &Py, conditional: &str, resources: Py) -> TResult<()> {
        if !list.truthy() {
            return Ok(());
        }
        let list = match list {
            Py::List(_) => list.clone(),
            other => Py::List(vec![other.clone()]),
        };
        self.policy_mut()?.set("Version", Py::s("2012-10-17"));
        let (allow, deny) = allow_deny(
            resources,
            crate::resources::pyval::plain(vec![(
                conditional,
                crate::resources::pyval::plain(vec![("aws:SourceIp", list)]),
            )]),
        );
        self.push_statements(vec![allow, deny], true)
    }

    fn add_vpc_policy(
        &mut self,
        endpoints: Option<&Py>,
        intrinsic_vpc: Option<&Py>,
        intrinsic_vpce: Option<&Py>,
        conditional: &str,
        resources: Py,
    ) -> TResult<()> {
        let mut cond = PyDict::py27();
        let push = |cond: &mut PyDict, key: &str, items: Vec<Py>| {
            let mut cur = match cond.get(key) {
                Some(Py::List(l)) => l.clone(),
                _ => vec![],
            };
            cur.extend(items);
            cond.set(key, Py::List(cur));
        };
        let iter = |v: &Py| -> Vec<Py> {
            match v {
                Py::List(l) => l.clone(),
                Py::Dict(d) => d.keys().into_iter().map(|k| d.key_py(&k)).collect(),
                Py::Str { s, uni } => s
                    .chars()
                    .map(|c| Py::Str {
                        s: c.to_string(),
                        uni: *uni,
                    })
                    .collect(),
                _ => vec![],
            }
        };
        if let Some(e) = endpoints {
            let items = iter(e);
            let vpce: Vec<Py> = items
                .iter()
                .filter(|x| x.as_str().is_some_and(|s| s.starts_with("vpce-")))
                .cloned()
                .collect();
            let vpc: Vec<Py> = items
                .iter()
                .filter(|x| x.as_str().is_some_and(|s| s.starts_with("vpc-")))
                .cloned()
                .collect();
            if !vpc.is_empty() {
                push(&mut cond, "aws:SourceVpc", vpc);
            }
            if !vpce.is_empty() {
                push(&mut cond, "aws:SourceVpce", vpce);
            }
        }
        if let Some(v) = intrinsic_vpc {
            push(&mut cond, "aws:SourceVpc", iter(v));
        }
        if let Some(v) = intrinsic_vpce {
            push(&mut cond, "aws:SourceVpce", iter(v));
        }
        let empty = |k: &str| !cond.get(k).is_some_and(Py::truthy);
        if empty("aws:SourceVpc") && empty("aws:SourceVpce") {
            return Ok(());
        }
        self.policy_mut()?.set("Version", Py::s("2012-10-17"));
        let (allow, deny) = allow_deny(
            resources,
            crate::resources::pyval::plain(vec![(conditional, Py::Dict(cond))]),
        );
        self.push_statements(vec![allow, deny], true)
    }

    /// `_get_method_path_uri_list`.
    fn method_path_uri_list(&self, path: &str, stage: &Py) -> TResult<Py> {
        let mut methods: Vec<Py> = Vec::new();
        let item = self.paths().get(path).unwrap_or(&Py::None);
        for pi in conditional_contents(item)? {
            validate_path_item_is_dict(pi, path)?;
            let d = pi.as_dict().unwrap();
            methods.extend(d.keys().into_iter().map(|k| d.key_py(&k)));
        }
        let p = path_without_trailing_slash(&self.path_key(path));
        let mut out = Vec::new();
        for m in methods {
            let ms = m.as_str().unwrap_or_default();
            let lower = ms.to_lowercase();
            let method = if lower == X_ANY_METHOD || lower == "any" {
                Py::s("*")
            } else {
                Py::Str {
                    s: ms.to_uppercase(),
                    uni: m.is_uni(),
                }
            };
            let resource = Py::Str {
                s: format!(
                    "execute-api:/${{__Stage__}}/{}{}",
                    method.as_str().unwrap(),
                    p.as_str().unwrap()
                ),
                uni: method.is_uni() || p.is_uni(),
            };
            out.push(fn_sub(
                resource,
                Some(crate::resources::pyval::plain(vec![(
                    "__Stage__",
                    stage.clone(),
                )])),
            ));
        }
        Ok(Py::List(out))
    }

    /// `add_request_parameters_to_method`. Each parameter is `(name, required, caching)`.
    pub fn add_request_parameters_to_method(
        &mut self,
        path: &str,
        method: &Py,
        params: &[(Py, Py, Py)],
    ) -> TResult<()> {
        self.for_each_method_definition(path, method, true, |def, _| {
            let mut existing = match def.get("parameters") {
                Some(Py::List(l)) => l.clone(),
                _ => vec![],
            };
            for (name, required, caching) in params {
                let n = name.as_str().unwrap_or_default();
                let loc_name = n.replace("method.request.", "");
                let (loc, pname) = loc_name.split_once('.').unwrap_or((&loc_name, ""));
                // `location = "query"` replaces the split piece with a literal.
                let loc = if loc == "querystring" {
                    Py::s("query")
                } else {
                    Py::Str {
                        s: loc.to_owned(),
                        uni: name.is_uni(),
                    }
                };
                let mut p = PyDict::py27();
                p.set("in", loc);
                p.set(
                    "name",
                    Py::Str {
                        s: pname.to_owned(),
                        uni: name.is_uni(),
                    },
                );
                p.set("required", required.clone());
                p.set("type", Py::s("string"));
                existing.push(Py::Dict(p));
                if caching.truthy() {
                    if let Some(i) = def.get_mut(X_APIGW_INTEGRATION).and_then(Py::as_dict_mut) {
                        let mut cache = match i.get(CACHE_KEY_PARAMETERS) {
                            Some(Py::List(l)) => l.clone(),
                            _ => vec![],
                        };
                        cache.push(name.clone());
                        i.set(CACHE_KEY_PARAMETERS, Py::List(cache));
                    }
                }
            }
            def.set("parameters", Py::List(existing));
            Ok(())
        })
    }

    /// `add_disable_execute_api_endpoint_extension`.
    pub fn add_disable_execute_api_endpoint_extension(&mut self, value: &Py) -> TResult<()> {
        let openapi3 = self
            .doc
            .get("openapi")
            .filter(|v| v.truthy())
            .is_some_and(|v| regex_matches(OPENAPI_VERSION_3_REGEX, v));
        let keys = [X_ENDPOINT_CONFIG, "disableExecuteApiEndpoint"];
        if openapi3 {
            let mut servers = self
                .doc
                .get("servers")
                .cloned()
                .unwrap_or_else(|| Py::List(vec![Py::Dict(PyDict::py27())]));
            if let Py::List(l) = &mut servers {
                for (i, c) in l.iter_mut().enumerate() {
                    dict_deep_set(c, &keys, value.clone()).map_err(|e| {
                        doc_err(format!(
                            "Invalid OpenAPI definition of 'servers[{i}]': {e}."
                        ))
                    })?;
                }
            }
            self.doc.set("servers", servers);
        } else {
            let mut doc = Py::Dict(std::mem::replace(&mut self.doc, PyDict::plain()));
            let r = dict_deep_set(&mut doc, &keys, value.clone());
            let Py::Dict(d) = doc else { unreachable!() };
            self.doc = d;
            r.map_err(|e| doc_err(format!("Invalid OpenAPI definition: {e}.")))?;
        }
        Ok(())
    }

    /// The `swagger` property: the edited document (a deep copy).
    pub fn swagger(&mut self) -> Py {
        if self.security_definitions.truthy() {
            self.doc
                .set(SECURITY_DEFINITIONS, self.security_definitions.clone());
        }
        if self.gateway_responses.truthy() {
            self.doc
                .set(X_APIGW_GATEWAY_RESPONSES, self.gateway_responses.clone());
        }
        if self.definitions.truthy() {
            self.doc.set("definitions", self.definitions.clone());
        }
        Py::Dict(self.doc.deepcopy())
    }
}

/// Shared mutable bits a per-method callback may touch.
struct EditorParts {
    security_definitions: Py,
    #[allow(dead_code)]
    doc_extra: Vec<(&'static str, Py)>,
}

fn add_awsiam_security_definition(sd: &mut Py) {
    let mut def = PyDict::py27();
    def.set(
        "AWS_IAM",
        py27(vec![
            ("x-amazon-apigateway-authtype", Py::s("awsSigv4")),
            ("type", Py::s("apiKey")),
            ("name", Py::s("Authorization")),
            ("in", Py::s("header")),
        ]),
    );
    if !sd.truthy() {
        *sd = Py::Dict(PyDict::py27());
    }
    if let Some(d) = sd.as_dict_mut() {
        if !d.contains_key("AWS_IAM") {
            d.update(&def);
        }
    }
}

fn add_apikey_security_definition(sd: &mut Py) -> TResult<()> {
    let mut def = PyDict::py27();
    def.set(
        "api_key",
        py27(vec![
            ("type", Py::s("apiKey")),
            ("name", Py::s("x-api-key")),
            ("in", Py::s("header")),
        ]),
    );
    if !sd.truthy() {
        *sd = Py::Dict(PyDict::py27());
    }
    let Some(d) = sd.as_dict_mut() else {
        return Err(Error::Cause(Cause::invalid_template(
            "securityDefinitions must be a dictionary.",
        )));
    };
    if !d.contains_key("api_key") {
        d.update(&def);
    }
    Ok(())
}

fn allow_deny(resources: Py, condition: Py) -> (Py, Py) {
    let allow = py27(vec![
        ("Effect", Py::s("Allow")),
        ("Action", Py::s("execute-api:Invoke")),
        ("Resource", resources.clone()),
        ("Principal", Py::s("*")),
    ]);
    let deny = py27(vec![
        ("Effect", Py::s("Deny")),
        ("Action", Py::s("execute-api:Invoke")),
        ("Resource", resources),
        ("Principal", Py::s("*")),
        ("Condition", condition),
    ]);
    (allow, deny)
}

/// `_make_cors_allowed_methods_for_path_item`.
fn cors_allowed_methods(item: &PyDict) -> String {
    let methods = item.keys();
    let mut allow: Vec<String> = if methods.iter().any(|m| m == X_ANY_METHOD) {
        ALL_HTTP_METHODS.iter().map(|s| s.to_string()).collect()
    } else {
        let mut m = methods;
        m.push("options".into());
        m
    };
    allow = allow.iter().map(|m| m.to_uppercase()).collect();
    allow.sort();
    allow.dedup();
    allow.join(",")
}

/// `_options_method_response_for_cors`.
fn options_response_for_cors(
    origins: &Py,
    headers: &Py,
    methods: &Py,
    max_age: &Py,
    allow_credentials: &Py,
) -> Py {
    let h = |k: &str| format!("method.response.header.{k}");
    let mut params = PyDict::py27();
    params.set(&h("Access-Control-Allow-Origin"), origins.clone());
    let string_type = || crate::resources::pyval::plain(vec![("type", Py::s("string"))]);
    let mut rh = PyDict::py27();
    rh.set("Access-Control-Allow-Origin", string_type());
    if headers.truthy() {
        params.set(&h("Access-Control-Allow-Headers"), headers.clone());
        rh.set("Access-Control-Allow-Headers", string_type());
    }
    if methods.truthy() {
        params.set(&h("Access-Control-Allow-Methods"), methods.clone());
        rh.set("Access-Control-Allow-Methods", string_type());
    }
    if *max_age != Py::None {
        params.set(&h("Access-Control-Max-Age"), max_age.clone());
        rh.set(
            "Access-Control-Max-Age",
            crate::resources::pyval::plain(vec![("type", Py::s("integer"))]),
        );
    }
    if *allow_credentials == Py::Bool(true) {
        params.set(&h("Access-Control-Allow-Credentials"), Py::s("'true'"));
        rh.set("Access-Control-Allow-Credentials", string_type());
    }
    use crate::resources::pyval::plain;
    let mut default = PyDict::py27();
    default.set("statusCode", Py::s("200"));
    default.set("responseParameters", Py::Dict(params));
    default.set(
        "responseTemplates",
        plain(vec![("application/json", Py::s("{}\n"))]),
    );
    let mut responses = PyDict::py27();
    responses.set("default", Py::Dict(default));
    let mut integ = PyDict::py27();
    integ.set("type", Py::s("mock"));
    integ.set(
        "requestTemplates",
        plain(vec![(
            "application/json",
            Py::s("{\n  \"statusCode\" : 200\n}\n"),
        )]),
    );
    integ.set("responses", Py::Dict(responses));
    let mut r200 = PyDict::py27();
    r200.set("description", Py::s("Default response for CORS method"));
    r200.set("headers", Py::Dict(rh));
    let mut out = PyDict::py27();
    out.set("summary", Py::s("CORS support"));
    out.set("consumes", Py::List(vec![Py::s("application/json")]));
    out.set("produces", Py::List(vec![Py::s("application/json")]));
    out.set(X_APIGW_INTEGRATION, Py::Dict(integ));
    out.set("responses", py27(vec![("200", Py::Dict(r200))]));
    Py::Dict(out)
}

/// `str(value)`.
pub fn py_str(v: &Py) -> String {
    match v {
        Py::Str { s, .. } => s.clone(),
        other => other.repr(),
    }
}

/// `InvalidValueType(relative_path)` text.
pub fn invalid_value_type(relative: &str) -> String {
    if relative.is_empty() {
        "It should be a map".into()
    } else {
        format!("The value of '{relative}' should be a map")
    }
}

/// `utils.dict_deep_set(d, "a.b", value)`; the error text is `InvalidValueType`'s.
pub fn dict_deep_set(d: &mut Py, keys: &[&str], value: Py) -> Result<(), String> {
    let mut cur = d;
    let mut walked = String::new();
    for k in &keys[..keys.len() - 1] {
        let Some(dict) = cur.as_dict_mut() else {
            return Err(invalid_value_type(&walked));
        };
        if !dict.contains_key(k) {
            dict.set(k, Py::Dict(PyDict::plain()));
        }
        cur = dict.get_mut(k).unwrap();
        if !walked.is_empty() {
            walked.push('.');
        }
        walked.push_str(k);
    }
    let Some(dict) = cur.as_dict_mut() else {
        return Err(invalid_value_type(&walked));
    };
    dict.set(keys[keys.len() - 1], value);
    Ok(())
}

/// `utils.dict_deep_get(d, path)`.
pub fn dict_deep_get<'a>(d: &'a Py, keys: &[&str]) -> Result<Option<&'a Py>, String> {
    let mut cur = d;
    let mut walked = String::new();
    for k in keys {
        if *cur == Py::None {
            return Ok(None);
        }
        let Some(dict) = cur.as_dict() else {
            return Err(invalid_value_type(&walked));
        };
        match dict.get(k) {
            Some(v) => cur = v,
            None => return Ok(None),
        }
        if !walked.is_empty() {
            walked.push('.');
        }
        walked.push_str(k);
    }
    Ok(Some(cur))
}

/// `is_intrinsic` re-export for callers.
pub fn intrinsic(v: &Py) -> bool {
    is_intrinsic(v)
}
