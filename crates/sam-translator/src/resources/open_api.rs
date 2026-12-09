//! `OpenApiEditor` (upstream `open_api/open_api.py`) and the parts of
//! `open_api/base_editor.py` it uses, on `serde_json::Value`.
//!
//! Upstream deep-copies the document in and out. Here the editor borrows the document and
//! copies it on its first edit, and [`OpenApiEditor::openapi`] moves its copy out;
//! [`OpenApiEditor::edit_in_place`] edits a document where it is, with no copy. No py27 key
//! ordering: the HttpApi output has no hash-derived logical ids, and the conformance
//! comparison ignores key order.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::{Cause, Error, TResult};
use crate::util::truthy;

pub const X_APIGW_INTEGRATION: &str = "x-amazon-apigateway-integration";
pub const X_ANY_METHOD: &str = "x-amazon-apigateway-any-method";
pub const X_APIGW_TAG_VALUE: &str = "x-amazon-apigateway-tag-value";
pub const X_APIGW_CORS: &str = "x-amazon-apigateway-cors";
pub const X_APIGW_ENDPOINT_CONFIG: &str = "x-amazon-apigateway-endpoint-configuration";
pub const DEFAULT_PATH: &str = "$default";
const SERVERS: &str = "servers";

/// `_DEFAULT_OPENAPI_TITLE`.
pub fn default_title() -> Value {
    json!({"Ref": "AWS::StackName"})
}

static OPENAPI_VERSION_3: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A3(\.\d)(\.\d)?\n?\z").unwrap());

/// `InvalidDocumentException([InvalidTemplateException(message)])`.
pub fn doc_err<T>(message: impl AsRef<str>) -> TResult<T> {
    Err(Error::document(Cause::invalid_template(message.as_ref())))
}

// ---------------------------------------------------------------------------------------
// Intrinsic helpers (`model/intrinsics.py`).

pub use sam_template::intrinsics::{is_intrinsic, is_intrinsic_no_value as is_no_value};

/// `make_conditional(condition, data)`.
pub fn make_conditional(condition: &Value, data: Value) -> Value {
    json!({"Fn::If": [condition, data, {"Ref": "AWS::NoValue"}]})
}

/// `make_shorthand`: `{"Ref": x}` -> `${x}`, `{"Fn::GetAtt": [a, b]}` -> `${a.b}`.
pub fn make_shorthand(v: &Value) -> String {
    if let Some(r) = v.get("Ref") {
        return format!("${{{}}}", crate::pyrepr::str_(r));
    }
    if let Some(Value::Array(a)) = v.get("Fn::GetAtt") {
        let parts: Vec<String> = a.iter().map(crate::pyrepr::str_).collect();
        return format!("${{{}}}", parts.join("."));
    }
    String::new()
}

/// `dict_deep_get` error (`InvalidValueType`) text.
pub fn invalid_value_type(relative_path: &str) -> String {
    if relative_path.is_empty() {
        "It should be a map".into()
    } else {
        format!("The value of '{relative_path}' should be a map")
    }
}

/// `dict_deep_get(d, path)`: `Err(message)` when a parent is not a map.
pub fn dict_deep_get<'a>(d: &'a Value, path: &str) -> Result<Option<&'a Value>, String> {
    let mut cur = Some(d);
    let mut rel = String::new();
    for node in path.split('.') {
        let Some(c) = cur.filter(|c| !c.is_null()) else {
            return Ok(None);
        };
        let Some(m) = c.as_object() else {
            return Err(invalid_value_type(&rel));
        };
        cur = m.get(node);
        rel = if rel.is_empty() {
            node.to_owned()
        } else {
            format!("{rel}.{node}")
        };
    }
    Ok(cur.filter(|c| !c.is_null()))
}

// ---------------------------------------------------------------------------------------
// BaseEditor.

/// `get_conditional_contents` over a borrowed item.
pub fn conditional_contents(item: &Value) -> TResult<Vec<&Value>> {
    if let Some(p) = item.as_object().and_then(|m| m.get("Fn::If")) {
        let Value::Array(a) = p else {
            return doc_err("Value of Fn::If must be a list.");
        };
        return Ok(a.iter().skip(1).filter(|c| !is_no_value(c)).collect());
    }
    Ok(vec![item])
}

/// `get_conditional_contents` over a mutable item.
pub fn conditional_contents_mut(item: &mut Value) -> TResult<Vec<&mut Value>> {
    let is_if = item.as_object().is_some_and(|m| m.contains_key("Fn::If"));
    if is_if {
        let Some(Value::Array(a)) = item.get_mut("Fn::If") else {
            return doc_err("Value of Fn::If must be a list.");
        };
        return Ok(a.iter_mut().skip(1).filter(|c| !is_no_value(c)).collect());
    }
    Ok(vec![item])
}

/// `_normalize_method_name`.
pub fn normalize_method(method: &str) -> String {
    let m = method.to_lowercase();
    if m == "any" {
        X_ANY_METHOD.to_owned()
    } else {
        m
    }
}

fn validate_path_item_is_dict(v: &Value, path: &str) -> TResult<()> {
    if v.is_object() {
        Ok(())
    } else {
        doc_err(format!(
            "Value of '{path}' path must be a dictionary according to Swagger spec."
        ))
    }
}

fn validate_method_definition_is_dict(v: &Value, path: &str, method: &str) -> TResult<()> {
    if v.is_object() {
        Ok(())
    } else {
        doc_err(format!(
            "Definition of method '{method}' for path '{path}' should be a map."
        ))
    }
}

fn method_definition_has_integration(md: &Value) -> bool {
    md.get(X_APIGW_INTEGRATION).is_some_and(truthy)
}

fn method_has_integration(raw: &Value, path: &str, method: &str) -> TResult<bool> {
    for md in conditional_contents(raw)? {
        validate_method_definition_is_dict(md, path, method)?;
        if method_definition_has_integration(md) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `get_path_without_trailing_slash`.
pub fn path_without_trailing_slash(path: &str) -> String {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\{([a-zA-Z0-9._-]+|proxy\+)\}").unwrap());
    RE.replace_all(path, "*").into_owned()
}

/// One authorizer as the editor sees it (`ApiGatewayV2Authorizer` subset).
pub trait SecurityScheme {
    fn authorization_scopes(&self) -> Option<&Value>;
}

// ---------------------------------------------------------------------------------------
// OpenApiEditor.

pub struct OpenApiEditor<'a> {
    /// Borrowed until the first edit, which copies it (upstream's `copy.deepcopy(doc)`).
    doc: Cow<'a, Map<String, Value>>,
    security_schemes: Map<String, Value>,
    tags: Value,
    info: Value,
}

impl<'a> OpenApiEditor<'a> {
    /// `OpenApiEditor.is_valid`.
    pub fn is_valid(data: &Value) -> bool {
        let Some(m) = data.as_object().filter(|m| !m.is_empty()) else {
            return false;
        };
        if !m.get("paths").is_some_and(Value::is_object) {
            return false;
        }
        match m.get("openapi").filter(|v| truthy(v)) {
            Some(v) => OPENAPI_VERSION_3.is_match(&crate::pyrepr::str_(v)),
            None => false,
        }
    }

    /// `gen_skeleton`.
    pub fn gen_skeleton() -> Value {
        json!({
            "openapi": "3.0.1",
            "info": {"version": "1.0", "title": default_title()},
            "paths": {},
        })
    }

    /// `OpenApiEditor(doc)`.
    pub fn new(doc: Option<&'a Value>) -> TResult<Self> {
        let (security_schemes, tags, info) = Self::parts(doc)?;
        Ok(OpenApiEditor {
            doc: Cow::Borrowed(doc.and_then(Value::as_object).expect("validated")),
            security_schemes,
            tags,
            info,
        })
    }

    /// `OpenApiEditor(doc)` that takes the document out of `doc` (leaving `null`) instead of
    /// copying it. `doc` is untouched when the document is not valid.
    fn take(doc: &mut Value) -> TResult<OpenApiEditor<'static>> {
        let (security_schemes, tags, info) = Self::parts(Some(doc))?;
        let Value::Object(doc) = std::mem::take(doc) else {
            unreachable!("validated")
        };
        Ok(OpenApiEditor {
            doc: Cow::Owned(doc),
            security_schemes,
            tags,
            info,
        })
    }

    /// `editor = OpenApiEditor(doc)`, `f(editor)`, then `doc = editor.openapi`, without
    /// upstream's two deep copies: the editor takes the document out of `doc`, `f` edits it
    /// there, and `doc` gets it back.
    ///
    /// `f` may change only `paths[path]` of the document. That item is saved first and put
    /// back when `f` fails, so a failed edit leaves `doc` as it was, as upstream's discarded
    /// copy does. `state` is what else `f` changes (an event's properties). Debug builds also
    /// run `f` on the copying editor with a clone of `state` and panic unless both give the
    /// same document (serialized, so key order counts), error and `state`.
    pub fn edit_in_place<S: Clone + std::fmt::Debug>(
        doc: &mut Value,
        path: &str,
        state: &mut S,
        f: impl Fn(&mut OpenApiEditor<'_>, &mut S) -> TResult<()>,
    ) -> TResult<()> {
        #[cfg(debug_assertions)]
        let reference = {
            let mut s = state.clone();
            let r = OpenApiEditor::new(Some(&*doc)).and_then(|mut e| {
                f(&mut e, &mut s)?;
                Ok(e.openapi())
            });
            let before = serde_json::to_string(doc).unwrap();
            let after = r.map(|d| serde_json::to_string(&d).unwrap());
            (before, after, format!("{s:?}"))
        };
        let result = Self::edit_taken(doc, path, state, &f);
        #[cfg(debug_assertions)]
        {
            let (before, after, s) = reference;
            let got = serde_json::to_string(doc).unwrap();
            match (&result, &after) {
                (Ok(()), Ok(want)) => assert_eq!(&got, want, "edit_in_place: document differs"),
                (Err(e), Err(want)) => {
                    assert_eq!(e, want, "edit_in_place: error differs");
                    assert_eq!(
                        got, before,
                        "edit_in_place: a failed edit changed the document"
                    );
                }
                _ => panic!("edit_in_place: {result:?}, the copying editor gave {after:?}"),
            }
            assert_eq!(format!("{state:?}"), s, "edit_in_place: state differs");
        }
        result
    }

    fn edit_taken<S>(
        doc: &mut Value,
        path: &str,
        state: &mut S,
        f: &impl Fn(&mut OpenApiEditor<'_>, &mut S) -> TResult<()>,
    ) -> TResult<()> {
        let mut editor = Self::take(doc)?;
        let saved = editor.paths().get(path).cloned();
        match f(&mut editor, state) {
            Ok(()) => {
                *doc = editor.openapi();
                Ok(())
            }
            Err(e) => {
                let paths = editor.paths_mut();
                match saved {
                    // An existing key keeps its place.
                    Some(item) => paths.insert(path.to_owned(), item),
                    // A path `f` added is the last one.
                    None => paths.shift_remove(path),
                };
                *doc = Value::Object(editor.doc.into_owned());
                Err(e)
            }
        }
    }

    /// `OpenApiEditor.__init__`'s validation and the parts it reads besides the document.
    fn parts(doc: Option<&Value>) -> TResult<(Map<String, Value>, Value, Value)> {
        let Some(doc) = doc.filter(|d| truthy(d) && Self::is_valid(d)) else {
            return doc_err(
                "Invalid OpenApi document. Invalid values or missing keys for 'openapi' or 'paths' in 'DefinitionBody'.",
            );
        };
        let get = |p: &str| -> TResult<Value> {
            match dict_deep_get(doc, p) {
                Ok(v) => Ok(v.filter(|v| truthy(v)).cloned().unwrap_or(Value::Null)),
                Err(e) => doc_err(format!("Invalid OpenApi document: {e}")),
            }
        };
        let security_schemes = match get("components.securitySchemes")? {
            Value::Object(m) => m,
            // shortcut: a non-map securitySchemes would make upstream crash on item
            // assignment; treated as absent.
            _ => Map::new(),
        };
        let tags = match get("tags")? {
            Value::Null => Value::Array(vec![]),
            t => t,
        };
        let info = match get("info")? {
            Value::Null => Value::Object(Map::new()),
            i => i,
        };
        Ok((security_schemes, tags, info))
    }

    fn paths(&self) -> &Map<String, Value> {
        self.doc["paths"].as_object().expect("validated")
    }

    fn paths_mut(&mut self) -> &mut Map<String, Value> {
        self.doc
            .to_mut()
            .get_mut("paths")
            .and_then(Value::as_object_mut)
            .expect("validated")
    }

    /// `iter_on_path`.
    pub fn iter_on_path(&self) -> Vec<String> {
        self.paths().keys().cloned().collect()
    }

    /// `has_path`.
    pub fn has_path(&self, path: &str, method: Option<&str>) -> TResult<bool> {
        let Some(item) = self.paths().get(path) else {
            return Ok(false);
        };
        if let Some(m) = method.map(normalize_method).filter(|m| !m.is_empty()) {
            for pi in conditional_contents(item)? {
                if !pi.as_object().is_some_and(|o| o.contains_key(&m)) {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// `has_integration`.
    pub fn has_integration(&self, path: &str, method: &str) -> TResult<bool> {
        let method = normalize_method(method);
        if !self.has_path(path, Some(&method))? {
            return Ok(false);
        }
        for pi in conditional_contents(&self.paths()[path])? {
            validate_path_item_is_dict(pi, path)?;
            let md = pi.get(&method);
            match md {
                Some(md @ Value::Object(_)) if method_has_integration(md, path, &method)? => {}
                _ => return Ok(false),
            }
        }
        Ok(true)
    }

    /// `add_path`.
    pub fn add_path(&mut self, path: &str, method: &str) -> TResult<()> {
        let method = normalize_method(method);
        let item = self
            .paths_mut()
            .entry(path.to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if !item.is_object() {
            return doc_err(format!(
                "Value of '{path}' path must be a dictionary according to Swagger spec."
            ));
        }
        for pi in conditional_contents_mut(item)? {
            if let Value::Object(m) = pi {
                m.entry(method.clone())
                    .or_insert_with(|| Value::Object(Map::new()));
            }
        }
        Ok(())
    }

    /// `iter_on_method_definitions_for_path_at_method`, applying `f` to each.
    fn for_each_method_definition(
        &mut self,
        path: &str,
        method: &str,
        skip_without_integration: bool,
        mut f: impl FnMut(&mut Map<String, Value>) -> TResult<()>,
    ) -> TResult<()> {
        let normalized = normalize_method(method);
        let mut null = Value::Null;
        let item = self.paths_mut().get_mut(path).unwrap_or(&mut null);
        for pi in conditional_contents_mut(item)? {
            validate_path_item_is_dict(pi, path)?;
            let mut null = Value::Null;
            let md = pi.get_mut(&normalized).unwrap_or(&mut null);
            for md in conditional_contents_mut(md)? {
                validate_method_definition_is_dict(md, path, method)?;
                if skip_without_integration && !method_definition_has_integration(md) {
                    continue;
                }
                f(md.as_object_mut().unwrap())?;
            }
        }
        Ok(())
    }

    /// `is_integration_function_logical_id_match`.
    pub fn is_integration_function_logical_id_match(
        &self,
        path: &str,
        method: &str,
        logical_id: &str,
    ) -> TResult<bool> {
        static ARN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([A-Za-z0-9]+\.Arn)").unwrap());
        if !self.has_integration(path, method)? {
            return Ok(false);
        }
        let normalized = normalize_method(method);
        let item = self.paths().get(path).unwrap_or(&Value::Null);
        for pi in conditional_contents(item)? {
            validate_path_item_is_dict(pi, path)?;
            let md = pi.get(&normalized).unwrap_or(&Value::Null);
            for md in conditional_contents(md)? {
                validate_method_definition_is_dict(md, path, &normalized)?;
                let integration = md
                    .get(X_APIGW_INTEGRATION)
                    .cloned()
                    .unwrap_or_else(|| Value::Object(Map::new()));
                if !integration.is_object() {
                    return doc_err(format!(
                        "Value of '{X_APIGW_INTEGRATION}' must be a dictionary according to Swagger spec."
                    ));
                }
                let Some(uri) = integration.get("uri").filter(|u| u.is_object()) else {
                    return Ok(false);
                };
                for content in conditional_contents(uri)? {
                    let arn = content.get("Fn::Sub").and_then(Value::as_str).unwrap_or("");
                    let first = ARN.captures(arn).map(|c| c[1].to_owned());
                    match first {
                        Some(m) if m.split(".Arn").next() == Some(logical_id) => {}
                        _ => return Ok(false),
                    }
                }
            }
        }
        Ok(true)
    }

    /// `add_lambda_integration`.
    pub fn add_lambda_integration(
        &mut self,
        path: &str,
        method: &str,
        integration_uri: Value,
        condition: Option<&Value>,
    ) -> TResult<()> {
        let method = normalize_method(method);
        if self.has_integration(path, &method)? {
            return Ok(());
        }
        self.add_path(path, &method)?;
        let uri = match condition {
            Some(c) => make_conditional(c, integration_uri),
            None => integration_uri,
        };
        let is_default = path == DEFAULT_PATH && method == X_ANY_METHOD;
        let mut null = Value::Null;
        let item = self.paths_mut().get_mut(path).unwrap_or(&mut null);
        for pi in conditional_contents_mut(item)? {
            validate_path_item_is_dict(pi, path)?;
            let slot = pi
                .as_object_mut()
                .unwrap()
                .entry(method.clone())
                .or_insert(Value::Null);
            if !slot.is_object() {
                *slot = Value::Object(Map::new());
            }
            let m = slot.as_object_mut().unwrap();
            let mut integ = Map::new();
            integ.insert("type".into(), "aws_proxy".into());
            integ.insert("httpMethod".into(), "POST".into());
            integ.insert("payloadFormatVersion".into(), "2.0".into());
            integ.insert("uri".into(), uri.clone());
            m.insert(X_APIGW_INTEGRATION.into(), Value::Object(integ));
            if is_default {
                m.insert("isDefaultRoute".into(), Value::Bool(true));
            }
            m.entry("responses")
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(c) = condition {
                let inner = std::mem::take(slot);
                *slot = make_conditional(c, inner);
            }
        }
        Ok(())
    }

    /// `add_timeout_to_method`.
    pub fn add_timeout_to_method(
        &mut self,
        path: &str,
        method: &str,
        timeout: &Value,
    ) -> TResult<()> {
        self.for_each_method_definition(path, method, true, |md| {
            if let Some(Value::Object(i)) = md.get_mut(X_APIGW_INTEGRATION) {
                i.insert("timeoutInMillis".into(), timeout.clone());
            }
            Ok(())
        })
    }

    /// `add_path_parameters_to_method`.
    pub fn add_path_parameters_to_method(
        &mut self,
        path: &str,
        method: &str,
        params: &[String],
    ) -> TResult<()> {
        self.for_each_method_definition(path, method, true, |md| {
            let parameters = md
                .entry("parameters")
                .or_insert_with(|| Value::Array(vec![]));
            let Value::Array(list) = parameters else {
                return Ok(());
            };
            for p in params {
                match list
                    .iter_mut()
                    .find(|e| e.get("name").and_then(Value::as_str) == Some(p))
                {
                    Some(Value::Object(e)) => {
                        e.insert("in".into(), "path".into());
                        e.insert("required".into(), Value::Bool(true));
                    }
                    _ => list.push(json!({"name": p, "in": "path", "required": true})),
                }
            }
            Ok(())
        })
    }

    /// `add_payload_format_version_to_method`.
    pub fn add_payload_format_version_to_method(
        &mut self,
        path: &str,
        method: &str,
        version: &Value,
    ) -> TResult<()> {
        self.for_each_method_definition(path, method, true, |md| {
            if let Some(Value::Object(i)) = md.get_mut(X_APIGW_INTEGRATION) {
                i.insert("payloadFormatVersion".into(), version.clone());
            }
            Ok(())
        })
    }

    /// `add_authorizers_security_definitions`.
    pub fn add_security_scheme(&mut self, name: &str, scheme: Value) {
        self.security_schemes.insert(name.to_owned(), scheme);
    }

    /// `set_path_default_authorizer`.
    pub fn set_path_default_authorizer<A: SecurityScheme>(
        &mut self,
        path: &str,
        default_authorizer: &str,
        authorizers: &indexmap::IndexMap<String, A>,
    ) -> TResult<()> {
        let scopes = authorizers
            .get(default_authorizer)
            .and_then(|a| a.authorization_scopes())
            .cloned()
            .unwrap_or_else(|| Value::Array(vec![]));
        let mut null = Value::Null;
        let item = self.paths_mut().get_mut(path).unwrap_or(&mut null);
        for pi in conditional_contents_mut(item)? {
            validate_path_item_is_dict(pi, path)?;
            let pi = pi.as_object_mut().unwrap();
            let keys: Vec<String> = pi.keys().cloned().collect();
            for method_name in keys {
                let normalized = normalize_method(&method_name);
                if normalized == "parameters" || normalized == "options" {
                    continue;
                }
                if !pi.contains_key(&normalized) {
                    return doc_err(format!(
                        "Could not find {normalized} in {path} within DefinitionBody."
                    ));
                }
                let method = pi.get_mut(&method_name).unwrap();
                for md in conditional_contents_mut(method)? {
                    validate_method_definition_is_dict(md, path, &method_name)?;
                    if !method_definition_has_integration(md) {
                        continue;
                    }
                    if md.get("security").is_some_and(truthy) {
                        continue;
                    }
                    let mut sd = Map::new();
                    sd.insert(default_authorizer.to_owned(), scopes.clone());
                    md["security"] = Value::Array(vec![Value::Object(sd)]);
                }
            }
        }
        Ok(())
    }

    /// `add_auth_to_method` (+ `_set_method_authorizer`).
    pub fn add_auth_to_method(
        &mut self,
        path: &str,
        method: &str,
        auth: &Value,
        api: &Value,
    ) -> TResult<()> {
        let method_authorizer = auth.get("Authorizer").filter(|a| truthy(a)).cloned();
        let scopes = auth
            .get("AuthorizationScopes")
            .cloned()
            .unwrap_or_else(|| Value::Array(vec![]));
        let authorizers = api
            .get("Auth")
            .filter(|a| truthy(a))
            .and_then(|a| a.get("Authorizers"))
            .cloned()
            .unwrap_or(Value::Null);
        let Some(name) = method_authorizer else {
            return Ok(());
        };
        let name = crate::pyrepr::str_(&name);
        let method_s = method.to_owned();
        self.for_each_method_definition(path, method, true, |md| {
            let mut sd = Map::new();
            sd.insert(name.clone(), Value::Array(vec![]));
            if name != "NONE" && name != "AWS_IAM" {
                let authorizer = authorizers
                    .get(&name)
                    .cloned()
                    .unwrap_or_else(|| Value::Object(Map::new()));
                if !authorizer.is_object() {
                    return doc_err(format!("Type of authorizer '{name}' must be a dictionary"));
                }
                let mut method_scopes = authorizer
                    .get("AuthorizationScopes")
                    .cloned()
                    .unwrap_or(Value::Null);
                if truthy(&scopes) {
                    method_scopes = scopes.clone();
                }
                if authorizers.get(&name).is_some_and(truthy) && truthy(&method_scopes) {
                    sd.insert(name.clone(), method_scopes);
                }
            }
            let existing = md
                .get("security")
                .cloned()
                .unwrap_or_else(|| Value::Array(vec![]));
            let Value::Array(mut security) = existing else {
                return doc_err(format!(
                    "Type of security for path {path} method {method_s} must be a list"
                ));
            };
            security.push(Value::Object(sd));
            md.insert("security".into(), Value::Array(security));
            Ok(())
        })
    }

    /// `add_tags`.
    pub fn add_tags(&mut self, tags: &Map<String, Value>) -> TResult<()> {
        for (name, value) in tags {
            let Value::Array(list) = &mut self.tags else {
                return doc_err(format!(
                    "Tags in OpenApi DefinitionBody needs to be a list. {} is a {} not a list.",
                    crate::pyrepr::str_(&self.tags),
                    crate::pyrepr::type_name(&self.tags)
                ));
            };
            match list
                .iter_mut()
                .find(|t| t.get("name").and_then(Value::as_str) == Some(name))
            {
                Some(Value::Object(t)) => {
                    t.insert(X_APIGW_TAG_VALUE.into(), value.clone());
                }
                _ => list.push(json!({"name": name, X_APIGW_TAG_VALUE: value})),
            }
        }
        Ok(())
    }

    /// `add_endpoint_config`.
    pub fn add_endpoint_config(&mut self, disable_execute_api_endpoint: &Value) -> TResult<()> {
        let mut servers = self
            .doc
            .get(SERVERS)
            .cloned()
            .unwrap_or_else(|| json!([{}]));
        match &mut servers {
            Value::Array(list) => {
                for config in list.iter_mut() {
                    let Value::Object(c) = config else {
                        return doc_err(format!(
                            "Value of '{SERVERS}' item must be a dictionary according to Swagger spec."
                        ));
                    };
                    let mut ep = c
                        .get(X_APIGW_ENDPOINT_CONFIG)
                        .cloned()
                        .unwrap_or_else(|| Value::Object(Map::new()));
                    if let Value::Object(e) = &mut ep {
                        e.insert(
                            "disableExecuteApiEndpoint".into(),
                            disable_execute_api_endpoint.clone(),
                        );
                    }
                    c.insert(X_APIGW_ENDPOINT_CONFIG.into(), ep);
                }
            }
            // Iterating a non-empty str or dict yields str items.
            other if truthy(other) => {
                return doc_err(format!(
                    "Value of '{SERVERS}' item must be a dictionary according to Swagger spec."
                ))
            }
            _ => {}
        }
        self.doc.to_mut().insert(SERVERS.into(), servers);
        Ok(())
    }

    /// `add_cors`.
    #[allow(clippy::too_many_arguments)]
    pub fn add_cors(
        &mut self,
        allow_origins: Option<&Value>,
        allow_headers: Option<&Value>,
        allow_methods: Option<&Value>,
        expose_headers: Option<&Value>,
        max_age: Option<&Value>,
        allow_credentials: Option<&Value>,
    ) -> TResult<()> {
        const HEADERS: [&str; 6] = [
            "allowOrigins",
            "allowHeaders",
            "allowMethods",
            "exposeHeaders",
            "maxAge",
            "allowCredentials",
        ];
        let mut cors = self
            .doc
            .get(X_APIGW_CORS)
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        let Value::Object(c) = &mut cors else {
            return doc_err(format!(
                "Value of '{X_APIGW_CORS}' must be a dictionary according to Swagger spec."
            ));
        };
        let t = |v: Option<&Value>| v.filter(|v| truthy(v)).cloned();
        match allow_origins {
            Some(o) if truthy(o) && is_intrinsic(o) => {
                let mut s = serde_json::to_string(o).unwrap();
                for h in HEADERS {
                    let keyword = format!("{}{}", h[..1].to_uppercase(), &h[1..]);
                    s = s.replace(&keyword, h);
                }
                if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&s) {
                    c.extend(m);
                }
            }
            _ => {
                if let Some(v) = t(allow_origins) {
                    c.insert(HEADERS[0].into(), v);
                }
                if let Some(v) = t(allow_headers) {
                    c.insert(HEADERS[1].into(), v);
                }
                if let Some(v) = t(allow_methods) {
                    c.insert(HEADERS[2].into(), v);
                }
                if let Some(v) = t(expose_headers) {
                    c.insert(HEADERS[3].into(), v);
                }
                if let Some(v) = max_age.filter(|v| !v.is_null()) {
                    c.insert(HEADERS[4].into(), v.clone());
                }
                if allow_credentials == Some(&Value::Bool(true)) {
                    c.insert(HEADERS[5].into(), Value::Bool(true));
                }
            }
        }
        self.doc.to_mut().insert(X_APIGW_CORS.into(), cors);
        Ok(())
    }

    /// `add_description`.
    pub fn add_description(&mut self, description: &Value) {
        if self.info.get("description").is_some_and(truthy) {
            return;
        }
        if let Value::Object(i) = &mut self.info {
            i.insert("description".into(), description.clone());
        }
    }

    /// `add_title`.
    pub fn add_title(&mut self, title: &Value) {
        if self.info.get("title") != Some(&default_title()) {
            return;
        }
        if let Value::Object(i) = &mut self.info {
            i.insert("title".into(), title.clone());
        }
    }

    /// `make_path_conditional`.
    pub fn make_path_conditional(&mut self, path: &str, condition: &str) {
        let paths = self.paths_mut();
        let inner = paths.get(path).cloned().unwrap_or(Value::Null);
        paths.insert(
            path.to_owned(),
            make_conditional(&Value::from(condition), inner),
        );
    }

    /// The `openapi` property: the edited document. Upstream returns a deep copy and drops
    /// the editor; every caller here does the same, so the document is moved out instead
    /// (copied only when the editor never edited the document it borrowed).
    pub fn openapi(self) -> Value {
        let mut doc = self.doc.into_owned();
        if truthy(&self.tags) {
            doc.insert("tags".into(), self.tags);
        }
        if !self.security_schemes.is_empty() {
            let comps = doc
                .entry("components")
                .or_insert_with(|| Value::Object(Map::new()));
            if !truthy(comps) {
                *comps = Value::Object(Map::new());
            }
            if let Value::Object(c) = comps {
                c.insert(
                    "securitySchemes".into(),
                    Value::Object(self.security_schemes),
                );
            }
        }
        if truthy(&self.info) {
            doc.insert("info".into(), self.info);
        }
        Value::Object(doc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validity_and_integration() {
        assert!(OpenApiEditor::is_valid(&OpenApiEditor::gen_skeleton()));
        assert!(!OpenApiEditor::is_valid(
            &json!({"openapi": "2.0", "paths": {}})
        ));
        let skeleton = OpenApiEditor::gen_skeleton();
        let mut e = OpenApiEditor::new(Some(&skeleton)).unwrap();
        let uri = json!({"Fn::Sub": "arn:${AWS::Partition}:apigateway:${AWS::Region}:lambda:path/2015-03-31/functions/${Fn.Arn}/invocations"});
        e.add_lambda_integration("$default", "any", uri, None)
            .unwrap();
        assert!(e.has_integration("$default", "ANY").unwrap());
        assert!(e
            .is_integration_function_logical_id_match("$default", X_ANY_METHOD, "Fn")
            .unwrap());
        let out = e.openapi();
        assert_eq!(
            out["paths"]["$default"][X_ANY_METHOD]["isDefaultRoute"],
            json!(true)
        );
        assert_eq!(path_without_trailing_slash("/a/{id}/{proxy+}"), "/a/*/*");
    }

    fn sample() -> Value {
        json!({
            "openapi": "3.0.1",
            "info": {"title": "t"},
            "paths": {"/a": {"get": {"responses": {}}}, "/b": {}},
            "tags": [{"name": "n"}],
        })
    }

    fn text(v: &Value) -> String {
        serde_json::to_string(v).unwrap()
    }

    #[test]
    fn edit_in_place_gives_the_copying_editors_document() {
        for path in ["/a", "/c"] {
            let original = sample();
            let mut want = OpenApiEditor::new(Some(&original)).unwrap();
            want.add_path(path, "post").unwrap();
            let want = want.openapi();

            let mut doc = sample();
            OpenApiEditor::edit_in_place(&mut doc, path, &mut (), |e, _| e.add_path(path, "post"))
                .unwrap();
            assert_eq!(text(&doc), text(&want), "{path}");
        }
    }

    #[test]
    fn a_failed_edit_in_place_leaves_the_document_as_it_was() {
        // An existing path keeps its place; a new one is removed again.
        for path in ["/a", "/c"] {
            let mut doc = sample();
            let mut calls = 0;
            let err = OpenApiEditor::edit_in_place(&mut doc, path, &mut calls, |e, calls| {
                *calls += 1;
                e.add_path(path, "post")?;
                doc_err("fails after the edit")
            })
            .unwrap_err();
            assert_eq!(text(&doc), text(&sample()), "{path}");
            assert!(format!("{err:?}").contains("fails after the edit"));
            assert!(calls >= 1);
        }
        // An invalid document is not taken.
        let mut doc = json!({"openapi": "2.0", "paths": {}});
        let before = text(&doc);
        OpenApiEditor::edit_in_place(&mut doc, "/a", &mut (), |_, _| Ok(())).unwrap_err();
        assert_eq!(text(&doc), before);
    }
}
