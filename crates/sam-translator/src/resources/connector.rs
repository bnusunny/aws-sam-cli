//! `AWS::Serverless::Connector` (upstream `model/sam_resources.py::SamConnector`,
//! `model/connector/connector.py`, `model/connector_profiles/profile.py`) and the
//! embedded `Connectors:` attribute (`Translator._get_embedded_connectors`).

use std::sync::LazyLock;

use regex::Regex;
use sam_template::intrinsics::is_intrinsic;
use serde_json::{json, Map, Value};

use crate::error::{Cause, Error, TResult};
use crate::model::{self, expect, prop, At, CfnResource, Expected, Parsed, PropSpec, V};
use crate::resources::ResourceKind;
use crate::translator::Ctx;
use crate::util::truthy;

pub const RESOURCE_TYPE: &str = "AWS::Serverless::Connector";

static DICT_ANY: V = V::DictOf(&V::Str, &V::Any);
static DEST: [V; 2] = [V::DictOf(&V::Str, &V::Any), V::ListOf(&DICT_ANY)];

const PROPS: &[PropSpec] = &[
    prop("Source", true, V::DictOf(&V::Str, &V::Any)),
    prop("Destination", true, V::OneOf(&DEST)),
    prop("Permissions", true, V::ListOf(&V::Str)),
];

pub static KIND: ResourceKind = ResourceKind {
    resource_type: RESOURCE_TYPE,
    validate_setattr: true,
    properties: PROPS,
    translate,
    referable: &[],
};

/// `profiles.json`, verbatim from upstream.
static PROFILE: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("connector_profiles.json")).expect("valid profiles.json")
});

static UNREPLACED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"%\{[\w.]+\}").unwrap());
static NEEDS_SUB: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\{.+\}").unwrap());

fn err(id: &str, msg: &str) -> Error {
    Cause::invalid_resource(id, msg).into()
}

// ---------------------------------------------------------------------------------------
// profile.py

fn get_profile(source_type: &str, dest_type: &str) -> Option<Map<String, Value>> {
    PROFILE["Permissions"]
        .get(source_type)?
        .get(dest_type)?
        .as_object()
        .cloned()
}

/// `_profile_replace_str`; `Err` is upstream's `ValueError` message.
fn replace_str(s: &str, replacements: &[(&str, Option<&Value>)]) -> Result<Value, String> {
    let mut s = s.to_owned();
    let mut res = Map::new();
    for (k, v) in replacements {
        let pattern = format!("%{{{k}}}");
        let sub_var: String = k.chars().filter(|c| c.is_alphanumeric()).collect();
        let present = s.contains(&pattern);
        if present && v.is_none() {
            return Err(format!("{k} is missing."));
        }
        if pattern == s {
            return Ok(v.cloned().unwrap_or(Value::Null));
        }
        if present {
            s = s.replace(&pattern, &format!("${{{sub_var}}}"));
            res.insert(sub_var, v.cloned().unwrap_or(Value::Null));
        }
    }
    if NEEDS_SUB.is_match(&s) {
        if res.is_empty() {
            return Ok(json!({ "Fn::Sub": s }));
        }
        return Ok(json!({ "Fn::Sub": [s, res] }));
    }
    Ok(Value::from(s))
}

/// `profile_replace(obj, replacements)` (`_map_nested`).
fn profile_replace(v: &Value, replacements: &[(&str, Option<&Value>)]) -> Result<Value, String> {
    Ok(match v {
        Value::Object(m) => {
            let mut out = Map::new();
            for (k, x) in m {
                out.insert(k.clone(), profile_replace(x, replacements)?);
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(
            a.iter()
                .map(|x| profile_replace(x, replacements))
                .collect::<Result<_, _>>()?,
        ),
        Value::String(s) => replace_str(s, replacements)?,
        other => other.clone(),
    })
}

/// `replace_cfn_resource_properties(resource_type, logical_id)`.
fn cfn_resource_properties(resource_type: &str, logical_id: &str) -> Value {
    let props = PROFILE["CfnResourceProperties"]
        .get(resource_type)
        .cloned()
        .unwrap_or_else(|| json!({}));
    let id = Value::from(logical_id);
    profile_replace(&props, &[("logicalId", Some(&id))]).unwrap_or(props)
}

// ---------------------------------------------------------------------------------------
// connector.py

/// `ConnectorResourceReference`.
#[derive(Debug, Default, Clone)]
struct ResourceRef {
    logical_id: Option<String>,
    resource_type: String,
    arn: Option<Value>,
    role_name: Option<Value>,
    queue_url: Option<Value>,
    resource_id: Option<Value>,
    name: Option<Value>,
    qualifier: Option<Value>,
}

/// `get_logical_id_from_intrinsic`.
fn logical_id_from_intrinsic(v: Option<&Value>) -> Option<String> {
    let v = v?;
    if !is_intrinsic(v) {
        return None;
    }
    if let Some(Value::String(s)) = v.get("Ref") {
        return Some(s.clone());
    }
    match v.get("Fn::GetAtt") {
        Some(Value::Array(a)) if a.len() == 2 => a[0].as_str().map(str::to_owned),
        Some(Value::String(s)) => {
            let t: Vec<&str> = s.split('.').collect();
            (t.len() == 2).then(|| t[0].to_owned())
        }
        _ => None,
    }
}

fn nonblank_str(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// `_SAM_TO_CFN_RESOURCE_TYPE`.
fn sam_to_cfn(t: &str) -> &str {
    match t {
        "AWS::Serverless::Function" => "AWS::Lambda::Function",
        "AWS::Serverless::StateMachine" => "AWS::StepFunctions::StateMachine",
        "AWS::Serverless::Api" => "AWS::ApiGateway::RestApi",
        "AWS::Serverless::HttpApi" => "AWS::ApiGatewayV2::Api",
        "AWS::Serverless::SimpleTable" => "AWS::DynamoDB::Table",
        t => t,
    }
}

fn present(v: Option<&Value>) -> Option<Value> {
    v.filter(|v| !v.is_null()).cloned()
}

/// `_get_resource_role_name` (with `_get_resource_role_property` / `_get_events_rule_role`).
fn role_name(connecting: &Map<String, Value>, cfn_props: &Value, props: &Value) -> Option<Value> {
    let role = match cfn_props.get("Inputs").and_then(|i| i.get("Role")) {
        Some(Value::String(p)) => props.get(p).cloned(),
        Some(Value::Object(f)) if f.get("Function") == Some(&json!("GetEventsRuleRole")) => {
            let cid = connecting.get("Id");
            let carn = connecting.get("Arn");
            let mut found = None;
            for t in props
                .get("Targets")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let tarn = t.get("Arn");
                let tid = logical_id_from_intrinsic(tarn);
                if (tid.is_some() && tid.as_deref() == cid.and_then(Value::as_str))
                    || (carn.is_some_and(truthy) && tarn == carn)
                {
                    found = t.get("RoleArn").cloned();
                    break;
                }
            }
            found
        }
        _ => None,
    }?;
    if !truthy(&role) {
        return None;
    }
    let id = logical_id_from_intrinsic(Some(&role))?;
    Some(json!({ "Ref": id }))
}

/// `get_resource_reference(obj, resource_resolver, connecting_obj)`; `Err` is the
/// `ConnectorResourceError` message.
fn resource_reference(
    obj: &Map<String, Value>,
    resources: &Map<String, Value>,
    connecting: &Map<String, Value>,
) -> Result<ResourceRef, String> {
    let id_provided = obj.contains_key("Id");
    let non_id = obj.keys().any(|k| k != "Id" && k != "Qualifier");
    if id_provided == non_id {
        return Err("Must provide 'Id' (with optional 'Qualifier') or a supported combination of other properties.".into());
    }
    let logical_id = obj.get("Id");
    if !logical_id.is_some_and(truthy) {
        let Some(t) = nonblank_str(obj.get("Type")) else {
            return Err("'Type' is missing or not a string.".into());
        };
        return Ok(ResourceRef {
            logical_id: None,
            resource_type: sam_to_cfn(t).to_owned(),
            arn: present(obj.get("Arn")),
            role_name: present(obj.get("RoleName")),
            queue_url: present(obj.get("QueueUrl")),
            resource_id: present(obj.get("ResourceId")),
            name: present(obj.get("Name")),
            qualifier: present(obj.get("Qualifier")),
        });
    }
    let Some(logical_id) = nonblank_str(logical_id) else {
        return Err("'Id' is missing or not a string.".into());
    };
    let Some(resource) = resources.get(logical_id).filter(|r| truthy(r)) else {
        return Err(format!(
            "Unable to find resource with logical ID '{logical_id}'."
        ));
    };
    let Some(resource_type) = nonblank_str(resource.get("Type")) else {
        return Err("'Type' is missing or not a string.".into());
    };
    let empty = json!({});
    let props = resource.get("Properties").unwrap_or(&empty);
    let cfn = cfn_resource_properties(resource_type, logical_id);
    let out = cfn.get("Outputs").cloned().unwrap_or_else(|| json!({}));
    let qualifier = if obj.contains_key("Qualifier") {
        present(obj.get("Qualifier"))
    } else {
        present(out.get("Qualifier"))
    };
    Ok(ResourceRef {
        logical_id: Some(logical_id.to_owned()),
        resource_type: resource_type.to_owned(),
        arn: present(out.get("Arn")),
        role_name: role_name(connecting, &cfn, props),
        queue_url: present(out.get("Url")),
        resource_id: present(out.get("Id")),
        name: present(out.get("Name")),
        qualifier,
    })
}

/// `insert_unique(xs, vs)`.
fn insert_unique(xs: Option<&Value>, vs: &[Value]) -> Value {
    let mut out = match xs {
        Some(Value::Array(a)) => a.clone(),
        Some(x) => vec![x.clone()],
        None => vec![],
    };
    for v in vs {
        if !out.contains(v) {
            out.push(v.clone());
        }
    }
    Value::Array(out)
}

/// `add_depends_on(logical_id, depends_on, resource_resolver)`.
fn add_depends_on(resources: &mut Map<String, Value>, logical_id: &str, dep: &str) {
    let Some(Value::Object(r)) = resources.get_mut(logical_id) else {
        return;
    };
    let deps = insert_unique(
        Some(r.get("DependsOn").unwrap_or(&json!([]))),
        &[Value::from(dep)],
    );
    r.insert("DependsOn".into(), deps);
}

/// `replace_depends_on_logical_id(logical_id, replacement, resource_resolver)`.
fn replace_depends_on(resources: &mut Map<String, Value>, logical_id: &str, replacement: &[Value]) {
    for r in resources.values_mut() {
        let Some(r) = r.as_object_mut() else { continue };
        let mut deps = match r.get("DependsOn") {
            Some(Value::Array(a)) => a.clone(),
            Some(x) => vec![x.clone()],
            None => vec![],
        };
        if let Some(pos) = deps.iter().position(|d| d.as_str() == Some(logical_id)) {
            deps.remove(pos);
            r.insert(
                "DependsOn".into(),
                insert_unique(Some(&Value::Array(deps)), replacement),
            );
        }
    }
}

/// `get_event_source_mappings(event_source_id, function_id, resource_resolver)`.
fn event_source_mappings(
    resources: &Map<String, Value>,
    source: &str,
    function: &str,
) -> Vec<String> {
    resources
        .iter()
        .filter(|(_, r)| r.get("Type") == Some(&json!("AWS::Lambda::EventSourceMapping")))
        .filter(|(_, r)| {
            let p = r.get("Properties");
            let f = logical_id_from_intrinsic(p.and_then(|p| p.get("FunctionName")));
            let e = logical_id_from_intrinsic(p.and_then(|p| p.get("EventSourceArn")));
            f.as_deref() == Some(function) && e.as_deref() == Some(source)
        })
        .map(|(id, _)| id.clone())
        .collect()
}

// ---------------------------------------------------------------------------------------
// SamConnector

fn output_resources<'c>(ctx: &'c mut Ctx<'_>) -> &'c mut Map<String, Value> {
    ctx.template["Resources"]
        .as_object_mut()
        .expect("Resources is a map")
}

fn translate(p: &mut Parsed, ctx: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    let id = p.logical_id.clone();
    let source = p
        .get("Source")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let (dests, multi) = match p.get("Destination") {
        Some(Value::Object(d)) => (vec![d.clone()], false),
        Some(Value::Array(a)) => (
            a.iter().filter_map(|d| d.as_object().cloned()).collect(),
            true,
        ),
        _ => (vec![], true),
    };
    let mut out = Vec::new();
    for (idx, dest) in dests.iter().enumerate() {
        let resources = ctx.template["Resources"].as_object().expect("map");
        let refs = resource_reference(dest, resources, &source)
            .and_then(|d| resource_reference(&source, resources, dest).map(|s| (s, d)));
        let (s, d) = refs.map_err(|e| err(&id, &e))?;
        let mut generated = generate_resources(p, &s, &d, idx, multi, ctx)?;
        add_connector_metadata(&id, &mut generated, ctx.sam_template(), &s, &d);
        out.extend(generated);
    }
    let ids: Vec<Value> = out
        .iter()
        .map(|r| Value::from(r.logical_id.clone()))
        .collect();
    replace_depends_on(output_resources(ctx), &id, &ids);
    if out.is_empty() {
        return Err(err(&id, "'Destination' is an empty list"));
    }
    Ok(out)
}

fn generate_resources(
    p: &Parsed,
    s: &ResourceRef,
    d: &ResourceRef,
    idx: usize,
    multi: bool,
    ctx: &mut Ctx<'_>,
) -> TResult<Vec<CfnResource>> {
    let id = &p.logical_id;
    let Some(profile) = get_profile(&s.resource_type, &d.resource_type) else {
        return Err(err(
            id,
            &format!(
                "Unable to create connector from {} to {}; it's not supported or the template is invalid.",
                s.resource_type, d.resource_type
            ),
        ));
    };
    // `list(set(self.Permissions))`: order is irrelevant below.
    let mut permissions: Vec<String> = Vec::new();
    for x in p
        .get("Permissions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let x = x.as_str().unwrap_or_default().to_owned();
        if !permissions.contains(&x) {
            permissions.push(x);
        }
    }
    let props = &profile["Properties"];
    let categories = props["AccessCategories"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let valid_str = categories.keys().cloned().collect::<Vec<_>>().join(", ");
    if permissions.is_empty() {
        return Err(err(
            id,
            &format!("'Permissions' cannot be empty; valid values are: {valid_str}."),
        ));
    }
    if permissions.iter().any(|x| !categories.contains_key(x)) {
        return Err(err(
            id,
            &format!(
                "Unsupported 'Permissions' provided for connector from {} to {}; valid values are: {valid_str}.",
                s.resource_type, d.resource_type
            ),
        ));
    }
    if let Some(Value::Array(combos)) = props.get("ValidAccessCategories").filter(|v| truthy(v)) {
        let sorted_combos: Vec<Vec<String>> = combos
            .iter()
            .map(|c| {
                let mut v: Vec<String> = c
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|x| x.as_str().map(str::to_owned))
                    .collect();
                v.sort();
                v
            })
            .collect();
        let mut mine = permissions.clone();
        mine.sort();
        if !sorted_combos.contains(&mine) {
            let combos_str = sorted_combos
                .iter()
                .map(|c| c.join(" + "))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(err(
                id,
                &format!(
                    "Unsupported 'Permissions' provided for connector from {} to {}; valid combinations are: {combos_str}.",
                    s.resource_type, d.resource_type
                ),
            ));
        }
    }
    let replacements: [(&str, Option<&Value>); 8] = [
        ("Source.Arn", s.arn.as_ref()),
        ("Destination.Arn", d.arn.as_ref()),
        ("Source.ResourceId", s.resource_id.as_ref()),
        ("Destination.ResourceId", d.resource_id.as_ref()),
        ("Source.Name", s.name.as_ref()),
        ("Destination.Name", d.name.as_ref()),
        ("Source.Qualifier", s.qualifier.as_ref()),
        ("Destination.Qualifier", d.qualifier.as_ref()),
    ];
    let props = profile_replace(props, &replacements).map_err(|e| err(id, &e))?;
    // shortcut: `verify_profile_variables_replaced` raises a bare ValueError upstream (a
    // crash); sam-rs fails as NotImplemented. No shipped profile reaches it.
    let dumped = sam_template::pyjson::dumps(&props, &sam_template::pyjson::DumpOptions::default());
    if let Some(m) = UNREPLACED.find(&dumped) {
        return Err(Error::NotImplemented(format!(
            "connector profile variable {} was not replaced (upstream raises ValueError)",
            m.as_str()
        )));
    }
    let source_policy = props.get("SourcePolicy").is_some_and(truthy);
    let (target, side) = if source_policy {
        (s, "Source")
    } else {
        (d, "Destination")
    };
    let name = |kind: &str| {
        if multi {
            format!("{id}{kind}Destination{idx}")
        } else {
            format!("{id}{kind}")
        }
    };
    let new = |logical_id: String, ty: &str| {
        let mut r = CfnResource::with_attributes(logical_id, ty, &p.attributes);
        r.depends_on = p.depends_on.clone();
        r
    };
    let statements = || {
        let mut st = Vec::new();
        for (cat, v) in props["AccessCategories"].as_object().into_iter().flatten() {
            if permissions.contains(cat) {
                if let Some(Value::Array(a)) = v.get("Statement") {
                    st.extend(a.iter().cloned());
                }
            }
        }
        json!({"Version": "2012-10-17", "Statement": st})
    };
    let ty = profile["Type"].as_str().unwrap_or_default();
    Ok(match ty {
        "AWS_IAM_ROLE_MANAGED_POLICY" => {
            let Some(role) = target.role_name.as_ref().filter(|v| truthy(v)) else {
                return Err(err(
                    id,
                    &format!("Unable to get IAM role name from '{side}' resource."),
                ));
            };
            let mut policy = new(name("Policy"), "AWS::IAM::ManagedPolicy");
            policy.set("PolicyDocument", statements());
            policy.set("Roles", json!([role]));
            let depended_by = props.get("DependedBy").and_then(Value::as_str);
            if let (Some("DESTINATION_EVENT_SOURCE_MAPPING"), Some(sid), Some(did)) =
                (depended_by, &s.logical_id, &d.logical_id)
            {
                let esm = event_source_mappings(output_resources(ctx), sid, did);
                if esm.len() == 1 {
                    add_depends_on(output_resources(ctx), &esm[0], &policy.logical_id);
                }
            }
            if let (Some("SOURCE"), Some(sid)) = (depended_by, &s.logical_id) {
                add_depends_on(output_resources(ctx), sid, &policy.logical_id);
            }
            vec![policy]
        }
        "AWS_SQS_QUEUE_POLICY" => {
            let Some(url) = target.queue_url.as_ref().filter(|v| truthy(v)) else {
                return Err(err(
                    id,
                    &format!("Unable to get SQS queue URL from '{side}' resource."),
                ));
            };
            let mut qp = new(name("QueuePolicy"), "AWS::SQS::QueuePolicy");
            qp.set("PolicyDocument", statements());
            qp.set("Queues", json!([url]));
            vec![qp]
        }
        "AWS_SNS_TOPIC_POLICY" => {
            let Some(arn) = target.arn.as_ref().filter(|v| truthy(v)) else {
                return Err(err(
                    id,
                    &format!("Unable to get SNS topic ARN from '{side}' resource."),
                ));
            };
            let mut tp = new(name("TopicPolicy"), "AWS::SNS::TopicPolicy");
            tp.set("Topics", json!([arn]));
            tp.set("PolicyDocument", statements());
            vec![tp]
        }
        "AWS_LAMBDA_PERMISSION" => {
            let Some(arn) = target.arn.as_ref().filter(|v| truthy(v)) else {
                return Err(err(
                    id,
                    &format!("Unable to get Lambda function ARN from '{side}' resource."),
                ));
            };
            let mut out = Vec::new();
            for (cat, perm) in props["AccessCategories"].as_object().into_iter().flatten() {
                if !permissions.contains(cat) {
                    continue;
                }
                let mut lp = new(
                    name(&format!("{cat}LambdaPermission")),
                    "AWS::Lambda::Permission",
                );
                lp.set("Action", perm.get("Action").cloned());
                lp.set("FunctionName", arn.clone());
                lp.set("Principal", perm.get("Principal").cloned());
                lp.set("SourceArn", perm.get("SourceArn").cloned());
                lp.set("SourceAccount", perm.get("SourceAccount").cloned());
                out.push(lp);
            }
            out
        }
        other => {
            return Err(Error::NotImplemented(format!(
                "connector profile type {other}"
            )))
        }
    })
}

/// `_add_connector_metadata`.
fn add_connector_metadata(
    id: &str,
    generated: &mut [CfnResource],
    original: &Value,
    s: &ResourceRef,
    d: &ResourceRef,
) {
    let orig_type = |r: &ResourceRef| {
        r.logical_id
            .as_ref()
            .and_then(|l| original.get("Resources")?.get(l)?.get("Type"))
            .filter(|t| truthy(t))
            .cloned()
            .unwrap_or_else(|| Value::from(r.resource_type.clone()))
    };
    let md = json!({ id: {
        "Source": {"Type": orig_type(s)},
        "Destination": {"Type": orig_type(d)},
    }});
    for r in generated {
        let mut m = match r.attributes.get("Metadata") {
            Some(Value::Object(m)) => m.clone(),
            _ => Map::new(),
        };
        m.insert("aws:sam:connectors".into(), md.clone());
        r.set_attribute("Metadata", Value::Object(m));
    }
}

/// `SamConnector.from_dict(logical_id, connector_dict).to_cloudformation(**kwargs)`, for
/// the connectors other SAM resources generate (GraphQLApi).
pub fn translate_dict(
    logical_id: &str,
    dict: &Map<String, Value>,
    ctx: &mut Ctx<'_>,
) -> TResult<Vec<CfnResource>> {
    model::validate_logical_id(logical_id)?;
    model::validate_resource_dict(logical_id, RESOURCE_TYPE, dict)?;
    let props = dict
        .get("Properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut parsed = model::assign_and_validate(logical_id, RESOURCE_TYPE, PROPS, &props, dict)?;
    translate(&mut parsed, ctx)
}

// ---------------------------------------------------------------------------------------
// Embedded connectors

/// `_get_generated_connector`: the `AWS::Serverless::Connector` resource dict.
fn generated_connector(
    source_id: &str,
    full_id: &str,
    connector_id: &str,
    connector: &Map<String, Value>,
) -> TResult<Map<String, Value>> {
    let mut c = connector.clone();
    c.insert("Type".into(), Value::from(RESOURCE_TYPE));
    let key = format!("Connectors.{connector_id}.Properties");
    let mut props = expect(
        c.get("Properties"),
        At::Attribute(source_id),
        &key,
        Expected::Map,
        None,
    )?
    .as_object()
    .cloned()
    .unwrap_or_default();
    let mut src = Map::new();
    src.insert("Id".into(), Value::from(source_id));
    if props.contains_key("SourceReference") {
        let sr = expect(
            props.get("SourceReference"),
            At::Resource(source_id),
            &format!("{key}.SourceReference"),
            Expected::Map,
            None,
        )?
        .as_object()
        .cloned()
        .unwrap_or_default();
        if sr.contains_key("Id") {
            return Err(err(
                connector_id,
                "'Id' shouldn't be defined in 'SourceReference'.",
            ));
        }
        src.extend(sr);
        props.shift_remove("SourceReference");
    }
    props.insert("Source".into(), Value::Object(src));
    c.insert("Properties".into(), Value::Object(props));

    // `SamConnector.from_dict(full_id, connector)` then `to_dict()`.
    model::validate_logical_id(full_id)?;
    model::validate_resource_dict(full_id, RESOURCE_TYPE, &c)?;
    let props = c
        .get("Properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let parsed = model::assign_and_validate(full_id, RESOURCE_TYPE, PROPS, &props, &c)?;
    let mut d = Map::new();
    d.insert("Type".into(), Value::from(RESOURCE_TYPE));
    if let Some(dep) = parsed.depends_on.as_ref().filter(|d| truthy(d)) {
        d.insert("DependsOn".into(), dep.clone());
    }
    for (k, v) in &parsed.attributes {
        d.insert(k.clone(), v.clone());
    }
    let mut out_props = Map::new();
    for spec in PROPS {
        if let Some(v) = parsed.get(spec.name) {
            out_props.insert(spec.name.to_owned(), v.clone());
        }
    }
    d.insert("Properties".into(), Value::Object(out_props));
    Ok(d)
}

/// The embedded-connector step of `Translator.translate`: expands every `Connectors:`
/// attribute into `AWS::Serverless::Connector` resources, removes the attributes, and
/// returns the errors upstream appends to `document_errors`.
pub fn expand_embedded_connectors(
    template: &mut Value,
    api: &mut crate::resources::api_state::State,
) -> TResult<Vec<Cause>> {
    let mut errors = Vec::new();
    let Some(resources) = template.get_mut("Resources").and_then(Value::as_object_mut) else {
        return Ok(errors);
    };
    let mut generated: Vec<(String, Map<String, Value>)> = Vec::new();
    for (source_id, resource) in resources.iter() {
        let Some(connectors) = resource.get("Connectors") else {
            continue;
        };
        let at = format!("{source_id}.Connectors");
        let connectors = match expect(
            Some(connectors),
            At::Attribute(source_id),
            &at,
            Expected::Map,
            None,
        ) {
            Ok(c) => c.as_object().cloned().unwrap_or_default(),
            Err(Error::Cause(c)) => {
                errors.push(c);
                continue;
            }
            Err(e) => return Err(e),
        };
        for (connector_id, connector) in &connectors {
            let full_id = format!("{source_id}{connector_id}");
            let r = (|| -> TResult<Map<String, Value>> {
                let Some(c) = connector.as_object() else {
                    return Err(err(
                        &full_id,
                        &format!("{source_id}.{full_id} should be a map."),
                    ));
                };
                let d = generated_connector(source_id, &full_id, connector_id, c)?;
                // `verify_unique_logical_id`: a Connector may never replace an existing id.
                if resources.contains_key(&full_id) {
                    return Err(Cause::duplicate_logical_id(
                        source_id,
                        &full_id,
                        RESOURCE_TYPE,
                        None,
                    )
                    .into());
                }
                Ok(d)
            })();
            match r {
                Ok(d) => generated.push((full_id, d)),
                Err(Error::Cause(c)) => errors.push(c),
                Err(e) => return Err(e),
            }
        }
    }
    // `resources.update(connector_resources)`: one dict of the generated connectors (a
    // repeated id keeps its first place and its last value), merged into the Resources
    // `Py27Dict`, which may resize it and reorder every resource.
    let mut ids: Vec<String> = Vec::new();
    for (id, d) in generated {
        if !resources.contains_key(&id) {
            ids.push(id.clone());
        }
        resources.insert(id, Value::Object(d));
    }
    api.resources_merged(resources, &ids);
    for r in resources.values_mut() {
        if let Some(r) = r.as_object_mut() {
            r.shift_remove("Connectors");
        }
    }
    Ok(errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_replace_matches_upstream() {
        let arn = json!({"Fn::GetAtt": ["T", "Arn"]});
        let r = [("Source.Arn", Some(&arn)), ("Destination.Arn", None)];
        assert_eq!(replace_str("%{Source.Arn}", &r).unwrap(), arn);
        assert_eq!(
            replace_str("%{Source.Arn}/index/*", &r).unwrap(),
            json!({"Fn::Sub": ["${SourceArn}/index/*", {"SourceArn": arn}]})
        );
        assert_eq!(
            replace_str("arn:${AWS::Partition}:x", &r).unwrap(),
            json!({"Fn::Sub": "arn:${AWS::Partition}:x"})
        );
        assert_eq!(
            replace_str("%{Destination.Arn}", &r).unwrap_err(),
            "Destination.Arn is missing."
        );
    }
}
