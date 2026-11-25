//! `AWS::Serverless::LayerVersion` (upstream `model/sam_resources.py::SamLayerVersion`).

use sam_template::intrinsics::is_intrinsic;
use sam_template::logical_id::LogicalIdGenerator;
use serde_json::{Map, Value};

use crate::error::{Cause, TResult};
use crate::model::{prop, CfnResource, Parsed, PropSpec, V};
use crate::resources::common::resolve_string_parameter;
use crate::resources::function::s3_location;
use crate::resources::ResourceKind;
use crate::translator::Ctx;
use crate::util::truthy;

static STR_OR_DICT: [V; 2] = [V::Str, V::Dict];
static STR_OR_DICT_V: V = V::OneOf(&STR_OR_DICT);

const PROPS: &[PropSpec] = &[
    prop("LayerName", false, V::OneOf(&STR_OR_DICT)),
    prop("Description", false, V::Str),
    prop("PublishLambdaVersion", false, V::Bool),
    prop("ContentUri", true, V::OneOf(&STR_OR_DICT)),
    prop("CompatibleArchitectures", false, V::ListOf(&STR_OR_DICT_V)),
    prop("CompatibleRuntimes", false, V::ListOf(&STR_OR_DICT_V)),
    prop("LicenseInfo", false, V::Str),
    prop("RetentionPolicy", false, V::Str),
];

pub static KIND: ResourceKind = ResourceKind {
    resource_type: "AWS::Serverless::LayerVersion",
    validate_setattr: true,
    properties: PROPS,
    translate,
    referable: &[],
};

const RETAIN: &str = "Retain";
const DELETE: &str = "Delete";
const OPTIONS: &str = "['Retain', 'Delete']";

fn err<T>(id: &str, msg: &str) -> TResult<T> {
    Err(Cause::invalid_resource(id, msg).into())
}

/// `_get_retention_policy_value`.
fn retention_policy_value(id: &str, rp: Option<&Value>) -> TResult<Option<&'static str>> {
    let Some(rp) = rp else { return Ok(None) };
    if is_intrinsic(rp) {
        return err(
            id,
            &format!(
                "'RetentionPolicy' does not accept intrinsic functions, please use one of the following options: {OPTIONS}"
            ),
        );
    }
    let Some(s) = rp.as_str() else {
        return err(
            id,
            &format!("Invalid 'RetentionPolicy' type, please use one of the following options: {OPTIONS}"),
        );
    };
    for option in [RETAIN, DELETE] {
        if s.to_lowercase() == option.to_lowercase() {
            return Ok(Some(option));
        }
    }
    err(
        id,
        &format!("'RetentionPolicy' must be one of the following options: {OPTIONS}."),
    )
}

/// `SamResourceMacro.to_dict()[logical_id]` of the SAM resource itself.
fn sam_resource_dict(p: &Parsed) -> Value {
    let mut d = Map::new();
    d.insert("Type".into(), Value::from(p.resource_type.clone()));
    if let Some(dep) = p.depends_on.as_ref().filter(|d| truthy(d)) {
        d.insert("DependsOn".into(), dep.clone());
    }
    for (k, v) in &p.attributes {
        d.insert(k.clone(), v.clone());
    }
    let mut props = Map::new();
    for spec in PROPS {
        if let Some(v) = p.get(spec.name) {
            props.insert(spec.name.to_owned(), v.clone());
        }
    }
    d.insert("Properties".into(), Value::Object(props));
    Value::Object(d)
}

fn set_opt(p: &mut Parsed, name: &str, v: Option<Value>) {
    match v {
        Some(v) => {
            p.props.insert(name.to_owned(), v);
        }
        None => {
            p.props.remove(name);
        }
    }
}

fn translate(p: &mut Parsed, ctx: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    let old_id = p.logical_id.clone();
    for name in ["LayerName", "LicenseInfo", "Description", "RetentionPolicy"] {
        let v = resolve_string_parameter(&old_id, ctx, p.get(name), name)?;
        set_opt(p, name, v);
    }
    let retention = retention_policy_value(&old_id, p.get("RetentionPolicy"))?;

    let mut attributes = p.passthrough_attributes();
    if !attributes.contains_key("DeletionPolicy") {
        attributes.insert("DeletionPolicy".into(), Value::from(RETAIN));
    }
    if let Some(r) = retention {
        attributes.insert("DeletionPolicy".into(), Value::from(r));
    }

    let mut hash_dict = sam_resource_dict(p);
    if let Some(m) = hash_dict.as_object_mut() {
        for a in ["DeletionPolicy", "UpdateReplacePolicy", "Metadata"] {
            m.shift_remove(a);
        }
    }
    let mut wrapped = Map::new();
    wrapped.insert(old_id.clone(), hash_dict);
    let new_id = LogicalIdGenerator::new(&old_id, Some(&Value::Object(wrapped)), None).gen();
    p.logical_id = new_id.clone();

    let mut l = CfnResource::with_attributes(&new_id, "AWS::Lambda::LayerVersion", &attributes);
    l.depends_on = p.depends_on.clone();
    if !p.truthy("LayerName") {
        p.props
            .insert("LayerName".into(), Value::from(old_id.clone()));
    }
    l.set("LayerName", p.get("LayerName").cloned());
    l.set("Description", p.get("Description").cloned());
    let content = p.get("ContentUri").cloned().unwrap_or(Value::Null);
    l.set(
        "Content",
        Value::Object(s3_location(&content, &new_id, "ContentUri")?),
    );
    l.set(
        "CompatibleArchitectures",
        p.get("CompatibleArchitectures").cloned(),
    );
    validate_architectures(&l)?;
    l.set("CompatibleRuntimes", p.get("CompatibleRuntimes").cloned());
    l.set("LicenseInfo", p.get("LicenseInfo").cloned());
    Ok(vec![l])
}

/// `_validate_architectures`.
fn validate_architectures(l: &CfnResource) -> TResult<()> {
    let default = Value::Array(vec![Value::from("x86_64")]);
    let archs = l
        .get("CompatibleArchitectures")
        .filter(|v| truthy(v))
        .unwrap_or(&default);
    if is_intrinsic(archs) {
        return Ok(());
    }
    for a in archs.as_array().into_iter().flatten() {
        if !is_intrinsic(a) && !matches!(a.as_str(), Some("arm64" | "x86_64")) {
            return err(
                &l.logical_id,
                "CompatibleArchitectures needs to be a list of 'x86_64' or 'arm64'",
            );
        }
    }
    Ok(())
}
