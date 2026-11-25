//! `AWS::Serverless::SimpleTable` (upstream `model/sam_resources.py::SamSimpleTable`).

use serde_json::{json, Value};

use crate::error::{Cause, TResult};
use crate::model::{expect_some, pass, prop, tag_list, At, CfnResource, Parsed, PropSpec, V};
use crate::pyrepr;
use crate::resources::ResourceKind;
use crate::translator::Ctx;
use crate::util::truthy;

static INT_OR_DICT: [V; 2] = [V::Int, V::Dict];
static INT_OR_DICT_V: V = V::OneOf(&INT_OR_DICT);
static STR_OR_DICT: [V; 2] = [V::Str, V::Dict];

const PROPS: &[PropSpec] = &[
    pass("PointInTimeRecoverySpecification"),
    prop("PrimaryKey", false, V::DictOf(&V::Str, &V::Str)),
    prop(
        "ProvisionedThroughput",
        false,
        V::DictOf(&V::Str, &INT_OR_DICT_V),
    ),
    prop("TableName", false, V::OneOf(&STR_OR_DICT)),
    prop("Tags", false, V::Dict),
    prop("SSESpecification", false, V::Dict),
];

pub static KIND: ResourceKind = ResourceKind {
    resource_type: "AWS::Serverless::SimpleTable",
    validate_setattr: true,
    properties: PROPS,
    translate,
    referable: &[],
};

/// `attribute_type_conversions` / `_convert_attribute_type`.
fn convert_attribute_type(id: &str, t: &Value) -> TResult<&'static str> {
    match t.as_str() {
        Some("String") => Ok("S"),
        Some("Number") => Ok("N"),
        Some("Binary") => Ok("B"),
        _ => Err(
            Cause::invalid_resource(id, &format!("Invalid 'Type' \"{}\".", pyrepr::str_(t))).into(),
        ),
    }
}

fn translate(p: &mut Parsed, _ctx: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    let id = p.logical_id.clone();
    let mut t = CfnResource::with_attributes(&id, "AWS::DynamoDB::Table", &p.attributes);
    t.depends_on = p.depends_on.clone();

    let (name, ty) = if let Some(pk) = p.get("PrimaryKey").filter(|v| truthy(v)) {
        let name = expect_some(pk.get("Name"), At::Resource(&id), "PrimaryKey.Name", None)?;
        let ty = expect_some(pk.get("Type"), At::Resource(&id), "PrimaryKey.Type", None)?;
        (name.clone(), convert_attribute_type(&id, ty)?)
    } else {
        (Value::from("id"), "S")
    };
    t.set(
        "AttributeDefinitions",
        json!([{"AttributeName": name, "AttributeType": ty}]),
    );
    t.set(
        "KeySchema",
        json!([{"AttributeName": name, "KeyType": "HASH"}]),
    );
    for name in ["PointInTimeRecoverySpecification"] {
        if p.truthy(name) {
            t.set(name, p.get(name).cloned());
        }
    }
    if p.truthy("ProvisionedThroughput") {
        t.set(
            "ProvisionedThroughput",
            p.get("ProvisionedThroughput").cloned(),
        );
    } else {
        t.set("BillingMode", Value::from("PAY_PER_REQUEST"));
    }
    for name in ["SSESpecification", "TableName"] {
        if p.truthy(name) {
            t.set(name, p.get(name).cloned());
        }
    }
    if p.truthy("Tags") {
        t.set(
            "Tags",
            Value::Array(tag_list(p.get("Tags").and_then(Value::as_object))),
        );
    }
    Ok(vec![t])
}
