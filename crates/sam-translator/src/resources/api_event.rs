//! The `Api` Function event source (upstream `model/eventsources/push.py::Api`).

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::{Cause, Error, TResult};
use crate::eventsources::{construct_permission, EventCtx, EventKind, FunctionTarget};
use crate::model::{self, prop, At, CfnResource, Expected, Parsed, V};
use crate::resources::api_plugins::rest_api_id_string;
use crate::resources::pyval::{Py, PyDict};
use crate::resources::swagger::{normalize_method, path_without_trailing_slash, SwaggerEditor};
use crate::translator::Ctx;

pub static KIND: EventKind = EventKind {
    event_type: "Api",
    properties: &[
        prop("Path", true, V::Str),
        prop("Method", true, V::Str),
        prop("RestApiId", true, V::Str),
        prop("Stage", false, V::Str),
        prop("Auth", false, V::Dict),
        prop("RequestModel", false, V::Dict),
        prop("RequestParameters", false, V::List),
        prop("TimeoutInMillis", false, V::Int),
        prop("ResponseTransferMode", false, V::Str),
    ],
    link: Some(link),
    translate,
};

fn event_err(id: &str, msg: impl AsRef<str>) -> Error {
    Cause::invalid_event(Some(id), msg.as_ref()).into()
}

/// `resources_to_link_for_rest_api`: `explicit_api_stage.suffix` (and the api id).
pub fn link_for_rest_api(
    resources: &Map<String, Value>,
    relative_id: &str,
    raw_rest_api_id: Option<&Value>,
) -> TResult<Map<String, Value>> {
    let mut suffix = Value::from("AllStages");
    let rest_api_id = rest_api_id_string(raw_rest_api_id);
    let mut out = Map::new();
    if let Some(Value::String(id)) = &rest_api_id {
        let api = model::expect(
            resources.get(id),
            At::Event(relative_id),
            "RestApiId",
            Expected::Map,
            Some("RestApiId property of Api event must reference a valid resource in the same template."),
        )?;
        let empty = json!({});
        let props = model::expect(
            Some(api.get("Properties").unwrap_or(&empty)),
            At::Attribute(id),
            "Properties",
            Expected::Map,
            None,
        )?;
        match props.get("StageName") {
            Some(Value::String(s)) if s.is_empty() => {
                return Err(Cause::invalid_resource(id, "StageName cannot be empty.").into())
            }
            Some(Value::String(_)) => suffix = props["StageName"].clone(),
            _ => suffix = Value::from("Stage"),
        }
        out.insert("explicit_api".into(), Value::Bool(true));
    }
    out.insert("api_id".into(), rest_api_id.unwrap_or(Value::Null));
    out.insert("suffix".into(), suffix);
    Ok(out)
}

fn link(p: &Parsed, ctx: &Ctx<'_>) -> TResult<Map<String, Value>> {
    link_for_rest_api(ctx.sam_resources(), p.event_id(), p.get("RestApiId"))
}

/// `_build_apigw_integration_uri`.
pub fn integration_uri(function: &FunctionTarget, partition: &str, mode: Option<&Value>) -> Py {
    let (version, path) = if mode.and_then(Value::as_str) == Some("RESPONSE_STREAM") {
        ("2021-11-15", "/response-streaming-invocations")
    } else {
        ("2015-03-31", "/invocations")
    };
    let (short, uni) = match &function.arn {
        Value::Object(m) if m.contains_key("Fn::GetAtt") => {
            let a = &m["Fn::GetAtt"];
            // The logical id is a key of the (py27) Resources dict.
            (
                format!(
                    "${{{}.{}}}",
                    a[0].as_str().unwrap_or(""),
                    a[1].as_str().unwrap_or("")
                ),
                true,
            )
        }
        Value::Object(m) => (
            format!(
                "${{{}}}",
                m.get("Ref").and_then(Value::as_str).unwrap_or("")
            ),
            false,
        ),
        other => (crate::pyrepr::str_(other), false),
    };
    let arn = format!(
        "arn:{partition}:apigateway:${{AWS::Region}}:lambda:path/{version}/functions/{short}{path}"
    );
    let mut d = PyDict::py27();
    d.set("Fn::Sub", Py::Str { s: arn, uni });
    Py::Dict(d)
}

fn translate(p: &mut Parsed, e: &mut EventCtx<'_>, ctx: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    let eid = p.event_id().to_owned();
    if let Some(Value::String(m)) = p.props.get_mut("Method") {
        *m = m.to_lowercase();
    }
    let suffix = e
        .linked
        .get("suffix")
        .cloned()
        .unwrap_or(Value::from("Prod"));
    let permission = permission(p, e.function, &suffix, ctx)?;
    // `self.Stage = suffix`
    p.props.insert("Stage".into(), suffix.clone());

    let api_id = e
        .linked
        .get("api_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let Some(api_id) = api_id.filter(|_| e.linked.contains_key("explicit_api")) else {
        return Ok(vec![permission]);
    };
    let mut api = ctx.load_api(&api_id);
    let ev = Py::from_template(&Value::Object(p.props.clone()));
    // The Stage value: StageName from the API (keeps its provenance) or a literal suffix.
    let stage = match api.get("StageName") {
        Some(s @ Py::Str { .. }) if suffix.is_string() && s.as_str() == suffix.as_str() => {
            s.clone()
        }
        _ => Py::from_plain(&suffix),
    };
    if api.get("__MANAGE_SWAGGER").is_some_and(Py::truthy)
        || api.get("MergeDefinitions").is_some_and(Py::truthy)
    {
        add_swagger_integration(&mut api, &api_id, &ev, &stage, e.function, ctx, &eid)?;
    }
    let auth = ev.get("Auth").filter(|a| a.truthy()).cloned();
    if let Some(auth) = auth.filter(|a| a.get("OverrideApiAuth").is_some_and(Py::truthy)) {
        if api.get("DefinitionBody").is_some_and(Py::truthy) {
            if !(auth.get("Authorizer").is_some_and(Py::truthy)
                || auth.get("ApiKeyRequired").is_some_and(Py::truthy)
                || auth.get("ResourcePolicy").is_some_and(Py::truthy))
            {
                return Err(event_err(&eid, "Must define one of: Authorizer, ApiKeyRequired or ResourcePolicy when using the OverrideApiAuth property."));
            }
            let mut editor = SwaggerEditor::new(api.get("DefinitionBody"))?;
            let method = ev.get("Method").cloned().unwrap_or(Py::None);
            let path = ev.get("Path").cloned().unwrap_or(Py::None);
            add_auth_to_swagger(
                &auth,
                &mut api,
                &api_id,
                &eid,
                &method,
                &path,
                &stage,
                &mut editor,
                ctx,
            )?;
            api.as_dict_mut()
                .unwrap()
                .set("DefinitionBody", editor.swagger());
        }
    }
    ctx.store_api(&api_id, api);
    Ok(vec![permission])
}

/// `_get_permissions` / `_get_permission`.
fn permission(
    p: &Parsed,
    f: &FunctionTarget,
    suffix: &Value,
    ctx: &Ctx<'_>,
) -> TResult<CfnResource> {
    let path = p.str("Path").unwrap_or_default();
    let path = Regex::new(r"^(.+)/$")
        .unwrap()
        .replace(path, "$1")
        .into_owned();
    let path = path_without_trailing_slash(&Py::s(path));
    let m = p.str("Method").unwrap_or_default();
    let method = if m.to_lowercase() == "any" {
        "*".to_owned()
    } else {
        m.to_uppercase()
    };
    let resource = format!(
        "${{__ApiId__}}/${{__Stage__}}/{method}{}",
        path.as_str().unwrap()
    );
    let arn = format!(
        "arn:{}:execute-api:${{AWS::Region}}:${{AWS::AccountId}}:{resource}",
        ctx.partition
    );
    let source_arn = json!({"Fn::Sub": [arn, {"__ApiId__": p.get("RestApiId").cloned().unwrap_or(Value::Null), "__Stage__": "*"}]});
    let suffix = crate::pyrepr::str_(suffix);
    Ok(construct_permission(
        p,
        f,
        "apigateway.amazonaws.com",
        Some(source_arn),
        None,
        &suffix,
        None,
        None,
    ))
}

/// `_add_swagger_integration`.
#[allow(clippy::too_many_arguments)]
fn add_swagger_integration(
    api: &mut Py,
    api_id: &str,
    ev: &Py,
    stage: &Py,
    function: &FunctionTarget,
    ctx: &mut Ctx<'_>,
    eid: &str,
) -> TResult<()> {
    let Some(body) = api
        .get("DefinitionBody")
        .filter(|b| **b != Py::None)
        .cloned()
    else {
        return Ok(());
    };
    let merge = api.get("MergeDefinitions").is_some_and(Py::truthy);
    let body = if merge {
        SwaggerEditor::gen_skeleton()
    } else {
        body
    };
    let mode = ev.get("ResponseTransferMode").map(Py::to_value);
    let uri = integration_uri(function, ctx.partition, mode.as_ref());
    let mut editor = SwaggerEditor::new(Some(&body))?;
    let path = ev.get("Path").cloned().unwrap_or(Py::None);
    let method = ev.get("Method").cloned().unwrap_or(Py::None);
    let ps = path.as_str().unwrap_or_default().to_owned();
    let ms = method.as_str().unwrap_or_default().to_owned();
    if editor.has_integration(&ps, &method)? {
        return Err(event_err(
            eid,
            format!("API method \"{ms}\" defined multiple times for path \"{ps}\"."),
        ));
    }
    let condition = function.attributes.get("Condition").map(Py::from_template);
    let method_auth = ev
        .get("Auth")
        .filter(|a| a.truthy())
        .cloned()
        .unwrap_or(Py::Dict(PyDict::py27()));
    model::expect(
        Some(&method_auth.to_value()),
        At::Event(eid),
        "Auth",
        Expected::Map,
        None,
    )?;
    let api_auth = api
        .get("Auth")
        .filter(|a| a.truthy())
        .cloned()
        .unwrap_or(Py::Dict(PyDict::py27()));
    model::expect(
        Some(&api_auth.to_value()),
        At::Resource(api_id),
        "Auth",
        Expected::Map,
        None,
    )?;
    editor.add_lambda_integration(
        &path,
        &method,
        uri,
        &method_auth,
        &api_auth,
        condition,
        ev.get("ResponseTransferMode"),
        ctx.partition,
    )?;
    if let Some(auth) = ev.get("Auth").filter(|a| a.truthy()) {
        add_auth_to_swagger(
            auth,
            api,
            api_id,
            eid,
            &method,
            &path,
            stage,
            &mut editor,
            ctx,
        )?;
    }
    if let Some(t) = ev.get("TimeoutInMillis").filter(|t| t.truthy()) {
        editor.add_timeout_to_method(&ps, &method, t)?;
    }
    if let Some(rm) = ev.get("RequestModel").filter(|r| r.truthy()) {
        request_model(api, &mut editor, rm, &ps, &method, &ms, eid)?;
    }
    if let Some(rp) = ev.get("RequestParameters").filter(|r| r.truthy()) {
        request_parameters(&mut editor, rp, &ps, &method, eid)?;
    }
    let new_body = if merge {
        merged_definitions(
            api_id,
            api.get("DefinitionBody").unwrap(),
            &mut editor,
            &path,
            &method,
        )?
    } else {
        editor.swagger()
    };
    api.as_dict_mut().unwrap().set("DefinitionBody", new_body);
    Ok(())
}

fn request_model(
    api: &Py,
    editor: &mut SwaggerEditor,
    rm: &Py,
    path: &str,
    method: &Py,
    ms: &str,
    eid: &str,
) -> TResult<()> {
    let Some(model) = rm.get("Model").filter(|m| m.truthy()) else {
        return Ok(());
    };
    let shown = crate::resources::swagger::py_str(model);
    let base =
        format!("Unable to set RequestModel [{shown}] on API method [{ms}] for path [{path}] ");
    let models = api.get("Models").filter(|m| m.truthy());
    let Some(models) = models else {
        return Err(event_err(
            eid,
            format!("{base}because the related API does not define any Models."),
        ));
    };
    if !crate::resources::pyval::is_intrinsic(models) && !models.is_dict() {
        return Err(event_err(
            eid,
            format!("{base}because the related API Models defined is of invalid type."),
        ));
    }
    let Some(name) = model.as_str() else {
        return Err(event_err(
            eid,
            format!("{base}because the related API does not contain valid Models."),
        ));
    };
    if !models.get(name).is_some_and(Py::truthy) {
        return Err(event_err(
            eid,
            format!("{base}because it wasn't defined in the API's Models."),
        ));
    }
    editor.add_request_model_to_method(path, method, rm)?;
    let vb = rm.get("ValidateBody").filter(|v| **v != Py::None);
    let vp = rm.get("ValidateParameters").filter(|v| **v != Py::None);
    if vb.is_some() || vp.is_some() {
        let vb = vb.cloned().unwrap_or(Py::Bool(false));
        let vp = vp.cloned().unwrap_or(Py::Bool(false));
        let (Py::Bool(b), Py::Bool(q)) = (vb, vp) else {
            return Err(event_err(eid, format!("Unable to set Validator to RequestModel [{shown}] on API method [{ms}] for path [{path}] ValidateBody and ValidateParameters must be a boolean type, strings or intrinsics are not supported.")));
        };
        editor.add_request_validator_to_method(path, method, b, q)?;
    }
    Ok(())
}

fn request_parameters(
    editor: &mut SwaggerEditor,
    rp: &Py,
    path: &str,
    method: &Py,
    eid: &str,
) -> TResult<()> {
    let key_re = Regex::new(r"^method\.request\.(querystring|path|header)\.").unwrap();
    let bad_key = "Invalid value for 'RequestParameters' property. Keys must be in the format 'method.request.[querystring|path|header].{value}', e.g 'method.request.header.Authorization'.";
    let mut params = Vec::new();
    for p in rp.as_list().cloned().unwrap_or_default() {
        match &p {
            Py::Dict(d) => {
                // Upstream's `next(iter(parameter.items()))` raises StopIteration on `{}`;
                // an empty map has no key in the required format.
                let Some((name, val)) = d.iter().next().map(|(k, v)| (d.key_py(&k), v.clone()))
                else {
                    return Err(event_err(eid, bad_key));
                };
                if !key_re.is_match(name.as_str().unwrap()) {
                    return Err(event_err(eid, bad_key));
                }
                let ok = val
                    .as_dict()
                    .is_some_and(|v| v.keys().iter().all(|k| k == "Required" || k == "Caching"));
                if !ok {
                    return Err(event_err(eid, "Invalid value for 'RequestParameters' property. Values must be an object, e.g { Required: true, Caching: false }"));
                }
                let required = val.get("Required").cloned().unwrap_or(Py::Bool(false));
                let caching = val.get("Caching").cloned().unwrap_or(Py::Bool(false));
                params.push((name, required, caching));
            }
            Py::Str { s, .. } => {
                if !key_re.is_match(s) {
                    return Err(event_err(eid, bad_key));
                }
                params.push((p.clone(), Py::Bool(false), Py::Bool(false)));
            }
            _ => {
                return Err(event_err(eid, "Invalid value for 'RequestParameters' property. Property must be either a string or an object"));
            }
        }
    }
    editor.add_request_parameters_to_method(path, method, &params)
}

/// `_get_merged_definitions`.
fn merged_definitions(
    api_id: &str,
    source: &Py,
    editor: &mut SwaggerEditor,
    path: &Py,
    method: &Py,
) -> TResult<Py> {
    let mut merged = match source {
        Py::Dict(d) => d.copy(),
        _ => PyDict::plain(),
    };
    let ps = path.as_str().unwrap_or_default().to_owned();
    let ms = method.as_str().unwrap_or_default().to_owned();
    let paths = merged.get("paths").filter(|p| p.truthy()).cloned();
    let mut paths = paths.unwrap_or(Py::Dict(PyDict::plain()));
    let existing = crate::resources::swagger::dict_deep_get(&paths, &[&ps, &ms])
        .map_err(|e| {
            Cause::invalid_resource(
                api_id,
                &format!("Property 'DefinitionBody' is invalid: {e}"),
            )
        })?
        .filter(|v| v.truthy())
        .cloned()
        .unwrap_or(Py::Dict(PyDict::plain()));
    model::expect(
        Some(&existing.to_value()),
        At::Resource(api_id),
        &format!("DefinitionBody.paths.{ps}.{ms}"),
        Expected::Map,
        None,
    )?;
    let norm = normalize_method(method);
    let dest = editor.swagger();
    let generated = dest
        .get("paths")
        .and_then(|p| p.get(&ps))
        .and_then(|p| p.get(norm.as_str().unwrap_or_default()))
        .cloned()
        .unwrap_or(Py::None);
    let mut m = PyDict::plain();
    for d in [&existing, &generated] {
        if let Some(d) = d.as_dict() {
            for (k, u, v) in d.iter_flags() {
                m.insert_key(&k, u, v.clone());
            }
        }
    }
    let pd = paths.as_dict_mut().unwrap();
    if !pd.contains_key(&ps) {
        let mut inner = PyDict::plain();
        inner.set_py_key(method, Py::Dict(m.clone()));
        pd.set_py_key(path, Py::Dict(inner));
    }
    if let Some(Py::Dict(item)) = pd.get_mut(&ps) {
        item.set_py_key(method, Py::Dict(m));
    }
    if merged.contains_key("paths") && merged.get("paths").is_some_and(Py::truthy) {
        merged.set("paths", paths);
    }
    Ok(Py::Dict(merged))
}

/// `Api.add_auth_to_swagger` (also used by StateMachine `Api` events).
#[allow(clippy::too_many_arguments)]
pub fn add_auth_to_swagger(
    event_auth: &Py,
    api: &mut Py,
    api_id: &str,
    eid: &str,
    method: &Py,
    path: &Py,
    stage: &Py,
    editor: &mut SwaggerEditor,
    ctx: &mut Ctx<'_>,
) -> TResult<()> {
    let ms = crate::resources::swagger::py_str(method);
    let ps = crate::resources::swagger::py_str(path);
    let method_authorizer = event_auth.get("Authorizer").filter(|v| v.truthy()).cloned();
    // `api_auth = intrinsics_resolver.resolve_parameter_refs(api.get("Auth"))`, in place.
    let api_auth = match api.get("Auth").cloned() {
        Some(a) => {
            let mut v = a.to_value();
            let r = ctx.intrinsics.resolve_parameter_refs(&mut v)?;
            let new = a.reconcile(&r);
            api.as_dict_mut().unwrap().set("Auth", new.clone());
            new
        }
        None => Py::None,
    };
    if let Some(ma) = &method_authorizer {
        let authorizers = api_auth
            .get("Authorizers")
            .filter(|a| a.truthy() && api_auth.truthy())
            .cloned();
        if let Some(a) = &authorizers {
            model::expect(
                Some(&a.to_value()),
                At::Resource(api_id),
                "Auth.Authorizers",
                Expected::Map,
                None,
            )?;
        }
        let shown = crate::resources::swagger::py_str(ma);
        if ma.as_str() != Some("AWS_IAM") {
            if ma.as_str() != Some("NONE") {
                let Some(a) = &authorizers else {
                    return Err(event_err(eid, format!("Unable to set Authorizer [{shown}] on API method [{ms}] for path [{ps}] because the related API does not define any Authorizers.")));
                };
                check_authorizer_types(eid, &ms, &ps, ma, Some(a))?;
                if !a.get(ma.as_str().unwrap()).is_some_and(Py::truthy) {
                    return Err(event_err(eid, format!("Unable to set Authorizer [{shown}] on API method [{ms}] for path [{ps}] because it wasn't defined in the API's Authorizers.")));
                }
            } else {
                check_authorizer_types(eid, &ms, &ps, ma, authorizers.as_ref())?;
                if !api_auth.truthy() || !api_auth.get("DefaultAuthorizer").is_some_and(Py::truthy)
                {
                    return Err(event_err(eid, format!("Unable to set Authorizer on API method [{ms}] for path [{ps}] because 'NONE' is only a valid value when a DefaultAuthorizer on the API is specified.")));
                }
            }
        }
    }
    if let Some(scopes) = event_auth.get("AuthorizationScopes").filter(|s| s.truthy()) {
        model::expect(
            Some(&scopes.to_value()),
            At::Event(eid),
            "Auth.AuthorizationScopes",
            Expected::List,
            None,
        )?;
        if method_authorizer.is_none() {
            return Err(event_err(
                eid,
                "AuthorizationScopes works only when Authorizer is set",
            ));
        }
    }
    let apikey = event_auth.get("ApiKeyRequired").filter(|v| **v != Py::None);
    if apikey.is_some_and(|v| !v.truthy())
        && (!api_auth.truthy() || !api_auth.get("ApiKeyRequired").is_some_and(Py::truthy))
    {
        return Err(event_err(eid, format!("Unable to set ApiKeyRequired [False] on API method [{ms}] for path [{ps}] because the related API does not specify any ApiKeyRequired.")));
    }
    if method_authorizer.is_some() || apikey.is_some() {
        editor.add_auth_to_method(&ps, method, event_auth, api)?;
    }
    if let Some(rp) = event_auth.get("ResourcePolicy").filter(|r| r.truthy()) {
        model::expect(
            Some(&rp.to_value()),
            At::Resource(eid),
            "Auth.ResourcePolicy",
            Expected::Map,
            None,
        )?;
        editor.add_resource_policy(rp, path, stage)?;
        if let Some(cs) = rp.get("CustomStatements").filter(|c| c.truthy()) {
            editor.add_custom_statements(cs)?;
        }
    }
    Ok(())
}

/// `_check_valid_authorizer_types` (IAM authorizers not enabled for REST).
fn check_authorizer_types(
    eid: &str,
    ms: &str,
    ps: &str,
    ma: &Py,
    authorizers: Option<&Py>,
) -> TResult<()> {
    if ma.as_str() == Some("NONE") {
        return Ok(());
    }
    if ma.as_str().is_none() || !authorizers.is_some_and(Py::is_dict) {
        return Err(event_err(eid, format!("Unable to set Authorizer [{}] on API method [{ms}] for path [{ps}]. The method authorizer must be a string with a corresponding dict entry in the api authorizer.", crate::resources::swagger::py_str(ma))));
    }
    Ok(())
}
