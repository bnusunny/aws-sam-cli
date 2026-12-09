//! The `HttpApi` Function event source (upstream `model/eventsources/push.py::HttpApi`,
//! `_build_apigw_integration_uri`, `_check_valid_authorizer_types`).

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::{event_err, Cause, Error, TResult};
use crate::eventsources::{construct_permission, EventCtx, EventKind, FunctionTarget};
use crate::model::{expect, prop, At, CfnResource, Expected, Parsed, PropSpec, V};
use crate::pyrepr;
use crate::resources::open_api::{self, make_shorthand, OpenApiEditor};
use crate::resources::pyval::Py;
use crate::translator::Ctx;
use crate::util::truthy;

const PROPERTIES: &[PropSpec] = &[
    prop("Path", false, V::Str),
    prop("Method", false, V::Str),
    prop("ApiId", false, V::Str),
    prop("Stage", false, V::Str),
    prop("Auth", false, V::Dict),
    prop("TimeoutInMillis", false, V::Int),
    prop("RouteSettings", false, V::Dict),
    prop("PayloadFormatVersion", false, V::Str),
];

/// `Api.get_rest_api_id_string`.
pub fn api_id_string(v: Option<&Value>) -> Option<Value> {
    match v {
        Some(Value::Object(m)) if m.contains_key("Ref") => m.get("Ref").cloned(),
        other => other.cloned(),
    }
}

/// `_build_apigw_integration_uri(function, "${AWS::Partition}")`.
pub fn integration_uri(function: &FunctionTarget) -> Value {
    json!({"Fn::Sub": format!(
        "arn:${{AWS::Partition}}:apigateway:${{AWS::Region}}:lambda:path/2015-03-31/functions/{}/invocations",
        make_shorthand(&function.arn)
    )})
}

fn translate(
    ev: &mut Parsed,
    ectx: &mut EventCtx<'_>,
    ctx: &mut Ctx<'_>,
) -> TResult<Vec<CfnResource>> {
    let method = ev.str("Method").unwrap_or("").to_lowercase();
    ev.props
        .insert("Method".into(), Value::from(method.clone()));
    let path = ev.str("Path").unwrap_or("").to_owned();

    let api_id = api_id_string(ev.get("ApiId"))
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    // A copy of the API's properties, and two more of the body per editor, as upstream makes,
    // would cost O(paths) per event. Only the properties besides the body are copied (they do
    // not grow with the paths); the body is read, and edited, where it is in the template.
    let props = ctx
        .sam_resources()
        .get(&api_id)
        .and_then(|r| r.get("Properties"));
    let api = props.map_or_else(|| Value::Object(Map::new()), without_body);
    let body = props.and_then(|p| p.get("DefinitionBody"));

    let mut resources = Vec::new();
    if let Some(p) = permission(ev, &method, &path, body, ectx.function)? {
        resources.push(p);
    }

    // An `AWS::Serverless::Api` target keeps a provenance mirror its Deployment hash reads.
    let rest_mirror = ctx.api.has_props(&api_id).then(|| ctx.load_api(&api_id));
    if add_openapi_integration(ev, &method, &path, &api, &api_id, ectx.function, ctx)? {
        if let Some(before) = rest_mirror {
            let edit = TemplateEdit {
                path: &path,
                method: &method,
                condition: ectx.function.attributes.contains_key("Condition"),
                uri_from_logical_id: ectx.function.arn.get("Fn::GetAtt").is_some(),
                payload_format_version: ev.truthy("PayloadFormatVersion"),
                path_parameters: path.contains('{'),
            };
            let after = rest_mirror_after_openapi_edit(
                &before,
                &ctx.sam_resources()[&api_id]["Properties"],
                &edit,
            );
            // The serde body takes the mirror's key order: a later `reconcile` would read a
            // reordered dict as a Globals merge.
            ctx.store_api(&api_id, after);
        }
    }
    Ok(resources)
}

/// What `_add_openapi_integration` wrote into `paths[path][method]` from template data,
/// which upstream's `to_py27_compatible_template` made `Py27UniStr` (the event's
/// `Events`, the function's `Condition`, the API's `Auth`).
struct TemplateEdit<'a> {
    path: &'a str,
    method: &'a str,
    /// `make_conditional(function.Condition, ...)` wraps the URI and the method.
    condition: bool,
    /// The integration URI concatenates the function's logical id
    /// (`_build_apigw_integration_uri` with `Fn::GetAtt`).
    uri_from_logical_id: bool,
    /// `add_payload_format_version_to_method(self.PayloadFormatVersion)`.
    payload_format_version: bool,
    /// `add_path_parameters_to_method`: `Py27UniStr(param)` names.
    path_parameters: bool,
}

/// An `AWS::Serverless::Api`'s provenance mirror after the OpenApiEditor (HttpApi code)
/// edited `paths[path][method]` on the serde side: what the editor builds is plain Python
/// data, except strings that come from the template (`Py27UniStr`, see [`TemplateEdit`]).
fn rest_mirror_after_openapi_edit(before: &Py, serde_props: &Value, edit: &TemplateEdit<'_>) -> Py {
    // `OpenApiEditor.__init__` deep-copies the body, and `editor.openapi` deep-copies it
    // again; a `Py27Dict` deepcopy re-adds its keys in iteration order, which reorders
    // colliding keys. Both copies change the hashed `str(swagger)`.
    let mut before = before.clone();
    deepcopy_body(&mut before);
    let mut after = before.reconcile_literal(serde_props);
    mark_uni_edits(&mut after, edit);
    deepcopy_body(&mut after);
    after
}

/// `props["DefinitionBody"] = copy.deepcopy(props["DefinitionBody"])`.
fn deepcopy_body(props: &mut Py) {
    if let Some(b) = props
        .as_dict_mut()
        .and_then(|p| p.get_mut("DefinitionBody"))
    {
        *b = b.deepcopy();
    }
}

/// `{"Fn::If": [cond, then, else]}`: mark `cond` as a `Py27UniStr`, return `then`.
fn conditional_then(v: &mut Py) -> Option<&mut Py> {
    let Some(Py::List(l)) = v.as_dict_mut()?.get_mut("Fn::If") else {
        return None;
    };
    if let Some(Py::Str { uni, .. }) = l.get_mut(0) {
        *uni = true;
    }
    l.get_mut(1)
}

/// Every string and key in `v` is a `Py27UniStr`.
fn mark_all_uni(v: &mut Py) {
    match v {
        Py::Str { uni, .. } => *uni = true,
        Py::List(l) => l.iter_mut().for_each(mark_all_uni),
        Py::Dict(d) => {
            for k in d.keys() {
                d.set_key_uni(&k, true);
                if let Some(x) = d.get_mut(&k) {
                    mark_all_uni(x);
                }
            }
        }
        _ => {}
    }
}

/// Mark what the editor took from the template as `Py27UniStr`.
fn mark_uni_edits(after: &mut Py, edit: &TemplateEdit<'_>) {
    let method = open_api::normalize_method(edit.method);
    let paths = after
        .as_dict_mut()
        .and_then(|p| p.get_mut("DefinitionBody"))
        .and_then(Py::as_dict_mut)
        .and_then(|b| b.get_mut("paths"))
        .and_then(Py::as_dict_mut);
    let Some(paths) = paths else { return };
    // The implicit HTTP API plugin fills in the `$default` / any-method literals.
    if edit.path != open_api::DEFAULT_PATH {
        paths.set_key_uni(edit.path, true);
    }
    let Some(item) = paths.get_mut(edit.path).and_then(Py::as_dict_mut) else {
        return;
    };
    if method != open_api::X_ANY_METHOD {
        item.set_key_uni(&method, true);
    }
    let Some(mut def) = item.get_mut(&method) else {
        return;
    };
    if edit.condition {
        match conditional_then(def) {
            Some(then) => def = then,
            None => return,
        }
    }
    let Some(def) = def.as_dict_mut() else { return };
    if let Some(integration) = def
        .get_mut(open_api::X_APIGW_INTEGRATION)
        .and_then(Py::as_dict_mut)
    {
        if let Some(mut uri) = integration.get_mut("uri") {
            if edit.condition && matches!(uri.get("Fn::If"), Some(Py::List(l)) if l.len() > 1) {
                uri = conditional_then(uri).expect("checked above");
            }
            if let (Some(Py::Str { uni, .. }), true) = (
                uri.as_dict_mut().and_then(|u| u.get_mut("Fn::Sub")),
                edit.uri_from_logical_id,
            ) {
                *uni = true;
            }
        }
        if edit.payload_format_version {
            if let Some(v) = integration.get_mut("payloadFormatVersion") {
                mark_all_uni(v);
            }
        }
    }
    // Existing entries came from the template; added ones name the event's (or the API's
    // default) authorizer and its scopes.
    if let Some(security) = def.get_mut("security") {
        mark_all_uni(security);
    }
    if edit.path_parameters {
        if let Some(Py::List(params)) = def.get_mut("parameters") {
            for name in params
                .iter_mut()
                .filter_map(Py::as_dict_mut)
                .filter_map(|p| p.get_mut("name"))
            {
                mark_all_uni(name);
            }
        }
    }
}

/// The API's properties without `DefinitionBody`: what the event code reads besides the body.
fn without_body(props: &Value) -> Value {
    match props {
        Value::Object(m) => Value::Object(
            m.iter()
                .filter(|(k, _)| *k != "DefinitionBody")
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// `_get_permission(resources_to_link, "*")`; `body` is the API's `DefinitionBody`.
fn permission(
    ev: &Parsed,
    method: &str,
    raw_path: &str,
    body: Option<&Value>,
    function: &FunctionTarget,
) -> TResult<Option<CfnResource>> {
    static TRAILING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(.+)/$").unwrap());
    let mut path = TRAILING.replace(raw_path, "$1").into_owned();

    let mut editor = None;
    if let Some(body) = body.filter(|b| truthy(b)) {
        match OpenApiEditor::new(Some(body)) {
            Ok(e) => editor = Some(e),
            Err(Error::Document(d)) => {
                let id = match ev.get("ApiId") {
                    Some(Value::Object(m)) => m.get("Ref").cloned().unwrap_or(Value::Null),
                    Some(v) => v.clone(),
                    None => Value::Null,
                };
                let msg: Vec<&str> = d.causes().iter().map(|c| c.message.as_str()).collect();
                return Err(Cause::invalid_resource(&pyrepr::str_(&id), &msg.join(" ")).into());
            }
            Err(e) => return Err(e),
        }
    }

    if path == open_api::DEFAULT_PATH {
        path = String::new();
    } else if let Some(e) = &editor {
        if e.is_integration_function_logical_id_match(
            open_api::DEFAULT_PATH,
            open_api::X_ANY_METHOD,
            &function.logical_id,
        )? {
            return Ok(None);
        }
    }
    let path = open_api::path_without_trailing_slash(&path);
    let m = if method == "any" || method == open_api::X_ANY_METHOD {
        "*".to_owned()
    } else {
        method.to_uppercase()
    };
    let mut resource = "${__ApiId__}/${__Stage__}".to_owned();
    if method == "any" && path == format!("/{}", open_api::DEFAULT_PATH) {
        resource.push_str(&path);
    } else {
        resource.push_str(&format!("/{m}{path}"));
    }
    let source_arn = json!({"Fn::Sub": [
        format!("arn:${{AWS::Partition}}:execute-api:${{AWS::Region}}:${{AWS::AccountId}}:{resource}"),
        {"__ApiId__": ev.get("ApiId").cloned().unwrap_or(Value::Null), "__Stage__": "*"},
    ]});
    Ok(Some(construct_permission(
        ev,
        function,
        "apigateway.amazonaws.com",
        Some(source_arn),
        None,
        "",
        None,
        None,
    )))
}

/// `_add_openapi_integration`; returns whether `api["DefinitionBody"]` was rewritten. `api`
/// is the API's properties without the body, which is edited in the template.
fn add_openapi_integration(
    ev: &mut Parsed,
    method: &str,
    path: &str,
    api: &Value,
    api_id: &str,
    function: &FunctionTarget,
    ctx: &mut Ctx<'_>,
) -> TResult<bool> {
    let has_body = ctx
        .sam_resources()
        .get(api_id)
        .and_then(|r| r.get("Properties"))
        .and_then(|p| p.get("DefinitionBody"))
        .is_some_and(|b| !b.is_null());
    if !has_body {
        return Ok(false);
    }
    let uri = integration_uri(function);
    let manage = api.get("__MANAGE_SWAGGER").is_some_and(truthy);
    // `api["DefinitionBody"] = editor.openapi` changes the template's API properties.
    let body = ctx
        .sam_resource_mut(api_id)
        .and_then(|r| r.get_mut("Properties"))
        .and_then(|p| p.get_mut("DefinitionBody"))
        .expect("checked above");
    OpenApiEditor::edit_in_place(body, path, ev, |editor, ev| {
        if manage && editor.has_integration(path, method)? {
            return event_err(
                ev.event_id(),
                format!("API method '{method}' defined multiple times for path '{path}'."),
            );
        }
        let condition = function.attributes.get("Condition");
        editor.add_lambda_integration(path, method, uri.clone(), condition)?;
        if ev.truthy("Auth") {
            add_auth_to_openapi_integration(ev, method, path, api, api_id, editor)?;
        }
        if let Some(t) = ev.get("TimeoutInMillis").filter(|t| truthy(t)).cloned() {
            editor.add_timeout_to_method(path, method, &t)?;
        }
        static PARAMS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\{(.*?)\}").unwrap());
        let params: Vec<String> = PARAMS
            .captures_iter(path)
            .map(|c| c[1].to_owned())
            .collect();
        if !params.is_empty() {
            editor.add_path_parameters_to_method(path, method, &params)?;
        }
        if let Some(v) = ev
            .get("PayloadFormatVersion")
            .filter(|v| truthy(v))
            .cloned()
        {
            editor.add_payload_format_version_to_method(path, method, &v)?;
        }
        Ok(())
    })?;
    Ok(true)
}

/// `_add_auth_to_openapi_integration`.
fn add_auth_to_openapi_integration(
    ev: &mut Parsed,
    method: &str,
    path: &str,
    api: &Value,
    api_id: &str,
    editor: &mut OpenApiEditor<'_>,
) -> TResult<()> {
    let id = ev.event_id().to_owned();
    let empty = Value::Object(Map::new());
    let api_auth = match api.as_object().and_then(|m| m.get("Auth")) {
        None => &empty,
        Some(a) => a,
    };
    expect(
        Some(api_auth),
        At::Resource(api_id),
        "Auth",
        Expected::Map,
        None,
    )?;
    let mut method_authorizer = ev.get("Auth").and_then(|a| a.get("Authorizer")).cloned();
    if !method_authorizer.as_ref().is_some_and(truthy) {
        match api_auth.get("DefaultAuthorizer").filter(|d| truthy(d)) {
            Some(d) => {
                method_authorizer = Some(d.clone());
                if let Some(Value::Object(a)) = ev.get_mut("Auth") {
                    a.insert("Authorizer".into(), d.clone());
                }
            }
            None => {
                return event_err(
                    &id,
                    "'Auth' section requires either an explicit 'Authorizer' set or a 'DefaultAuthorizer' configured on the HttpApi.",
                )
            }
        }
    }
    let method_authorizer = method_authorizer.unwrap();
    let api_auth_truthy = truthy(api_auth);
    let api_authorizers = if api_auth_truthy {
        api_auth.get("Authorizers").cloned().unwrap_or(Value::Null)
    } else {
        api_auth.clone()
    };
    let iam_enabled =
        api_auth_truthy && api_auth.get("EnableIamAuthorizer") == Some(&Value::Bool(true));
    let ma_str = method_authorizer.as_str();
    let shown = pyrepr::str_(&method_authorizer);

    // `_check_valid_authorizer_types`.
    if ma_str != Some("NONE")
        && !(ma_str == Some("AWS_IAM") && iam_enabled)
        && (ma_str.is_none() || !api_authorizers.is_object())
    {
        return event_err(
            &id,
            format!("Unable to set Authorizer [{shown}] on API method [{method}] for path [{path}]. The method authorizer must be a string with a corresponding dict entry in the api authorizer."),
        );
    }

    if ma_str == Some("NONE") {
        if !api_auth.get("DefaultAuthorizer").is_some_and(truthy) {
            return event_err(
                &id,
                format!("Unable to set Authorizer on API method [{method}] for path [{path}] because 'NONE' is only a valid value when a DefaultAuthorizer on the API is specified."),
            );
        }
    } else if (ma_str == Some("AWS_IAM") && !iam_enabled) || ma_str != Some("AWS_IAM") {
        if !truthy(&api_authorizers) {
            return event_err(
                &id,
                format!("Unable to set Authorizer [{shown}] on API method [{method}] for path [{path}] because the related API does not define any Authorizers."),
            );
        }
        if !api_authorizers
            .get(ma_str.unwrap_or(""))
            .is_some_and(truthy)
        {
            return event_err(
                &id,
                format!("Unable to set Authorizer [{shown}] on API method [{method}] for path [{path}] because it wasn't defined in the API's Authorizers."),
            );
        }
    }

    let auth = ev.get("Auth").cloned().unwrap_or(Value::Null);
    if auth
        .get("AuthorizationScopes")
        .is_some_and(|s| truthy(s) && !s.is_array())
    {
        return event_err(
            &id,
            format!("Unable to set Authorizer on API method [{method}] for path [{path}] because 'AuthorizationScopes' must be a list of strings."),
        );
    }
    editor.add_auth_to_method(path, method, &auth, api)
}

pub static KIND: EventKind = EventKind {
    event_type: "HttpApi",
    properties: PROPERTIES,
    link: None,
    translate,
};
