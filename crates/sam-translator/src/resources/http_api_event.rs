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
    let mut api = ctx
        .sam_resources()
        .get(&api_id)
        .and_then(|r| r.get("Properties"))
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));

    let mut resources = Vec::new();
    if let Some(p) = permission(ev, &method, &path, &api, ectx.function)? {
        resources.push(p);
    }

    // An `AWS::Serverless::Api` target keeps a provenance mirror its Deployment hash reads.
    let rest_mirror = ctx.api.has_props(&api_id).then(|| ctx.load_api(&api_id));
    if add_openapi_integration(ev, &method, &path, &mut api, &api_id, ectx.function)? {
        // `api["DefinitionBody"] = editor.openapi` mutates the template's API properties.
        if let Some(Value::Object(props)) = ctx
            .sam_resources_mut()
            .get_mut(&api_id)
            .and_then(|r| r.get_mut("Properties"))
        {
            props.insert("DefinitionBody".into(), api["DefinitionBody"].clone());
        }
        if let Some(before) = rest_mirror {
            let after = rest_mirror_after_openapi_edit(
                &before,
                &ctx.sam_resources()[&api_id]["Properties"],
                &path,
                &method,
                ectx.function.arn.get("Fn::GetAtt").is_some(),
            );
            ctx.api.set_props(&api_id, after);
        }
    }
    Ok(resources)
}

/// An `AWS::Serverless::Api`'s provenance mirror after the OpenApiEditor (HttpApi code)
/// edited `paths[path][method]` on the serde side: what the editor builds is plain Python
/// data, except strings that come from the template (`Py27UniStr`). `uri_from_logical_id`:
/// the integration URI concatenates the function's logical id
/// (`_build_apigw_integration_uri` with `Fn::GetAtt`).
// shortcut: only the path and method keys and the integration URI are marked; values
// from the event's Auth, PayloadFormatVersion or the function's Condition stay plain
// (no fixture writes those into an AWS::Serverless::Api). Upgrade if one does.
fn rest_mirror_after_openapi_edit(
    before: &Py,
    serde_props: &Value,
    path: &str,
    method: &str,
    uri_from_logical_id: bool,
) -> Py {
    let mut after = before.reconcile_literal(serde_props);
    let method = open_api::normalize_method(method);
    let paths = after
        .as_dict_mut()
        .and_then(|p| p.get_mut("DefinitionBody"))
        .and_then(Py::as_dict_mut)
        .and_then(|b| b.get_mut("paths"))
        .and_then(Py::as_dict_mut);
    let Some(paths) = paths else { return after };
    // The implicit HTTP API plugin fills in the `$default` / any-method literals.
    if path != open_api::DEFAULT_PATH {
        paths.set_key_uni(path, true);
    }
    let Some(item) = paths.get_mut(path).and_then(Py::as_dict_mut) else {
        return after;
    };
    if method != open_api::X_ANY_METHOD {
        item.set_key_uni(&method, true);
    }
    let uri = item
        .get_mut(&method)
        .and_then(Py::as_dict_mut)
        .and_then(|m| m.get_mut(open_api::X_APIGW_INTEGRATION))
        .and_then(Py::as_dict_mut)
        .and_then(|i| i.get_mut("uri"))
        .and_then(Py::as_dict_mut)
        .and_then(|u| u.get_mut("Fn::Sub"));
    if let (Some(Py::Str { uni, .. }), true) = (uri, uri_from_logical_id) {
        *uni = true;
    }
    after
}

/// `_get_permission(resources_to_link, "*")`.
fn permission(
    ev: &Parsed,
    method: &str,
    raw_path: &str,
    api: &Value,
    function: &FunctionTarget,
) -> TResult<Option<CfnResource>> {
    static TRAILING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(.+)/$").unwrap());
    let mut path = TRAILING.replace(raw_path, "$1").into_owned();

    let mut editor = None;
    if let Some(body) = api.get("DefinitionBody").filter(|b| truthy(b)) {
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

/// `_add_openapi_integration`; returns whether `api["DefinitionBody"]` was rewritten.
fn add_openapi_integration(
    ev: &mut Parsed,
    method: &str,
    path: &str,
    api: &mut Value,
    api_id: &str,
    function: &FunctionTarget,
) -> TResult<bool> {
    let Some(body) = api.get("DefinitionBody").filter(|b| !b.is_null()) else {
        return Ok(false);
    };
    let uri = integration_uri(function);
    let mut editor = OpenApiEditor::new(Some(body))?;
    let manage = api.get("__MANAGE_SWAGGER").is_some_and(truthy);
    if manage && editor.has_integration(path, method)? {
        return event_err(
            ev.event_id(),
            format!("API method '{method}' defined multiple times for path '{path}'."),
        );
    }
    let condition = function.attributes.get("Condition");
    editor.add_lambda_integration(path, method, uri, condition)?;
    if ev.truthy("Auth") {
        add_auth_to_openapi_integration(ev, method, path, api, api_id, &mut editor)?;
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
    api["DefinitionBody"] = editor.openapi();
    Ok(true)
}

/// `_add_auth_to_openapi_integration`.
fn add_auth_to_openapi_integration(
    ev: &mut Parsed,
    method: &str,
    path: &str,
    api: &Value,
    api_id: &str,
    editor: &mut OpenApiEditor,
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
