//! Helpers shared by the 2026 generator-based SAM types (CapacityProvider,
//! NetworkConnector, MicrovmImage, WebFunction).

use serde_json::{json, Map, Value};

use crate::model::{tag_list, CfnResource};
use crate::util::truthy_opt;

/// The generators' `_transform_tags(tags)`: user tags plus `lambda:createdBy: SAM` last.
pub fn sam_tags(tags: Option<&Value>) -> Value {
    let mut t = tags.and_then(Value::as_object).cloned().unwrap_or_default();
    t.insert("lambda:createdBy".into(), Value::from("SAM"));
    Value::Array(tag_list(Some(&t)))
}

/// `SamResourceMacro.propagate_tags_combine`.
pub fn propagate_tags_combine(
    resources: &mut [CfnResource],
    tags: Option<&Value>,
    propagate: Option<&Value>,
) {
    let Some(Value::Object(tags)) = tags else {
        return;
    };
    if !truthy_opt(propagate) || tags.is_empty() {
        return;
    }
    for r in resources {
        if !r.has_tags_property() {
            continue;
        }
        match r.get("Tags") {
            Some(Value::Array(existing)) if !existing.is_empty() => {
                let mut combined: Vec<(Value, Value)> = Vec::new();
                for t in existing.iter().cloned().chain(tag_list(Some(tags))) {
                    let k = t["Key"].clone();
                    let v = t["Value"].clone();
                    match combined.iter_mut().find(|(ck, _)| *ck == k) {
                        Some(slot) => slot.1 = v,
                        None => combined.push((k, v)),
                    }
                }
                let list = combined
                    .into_iter()
                    .map(|(k, v)| json!({"Key": k, "Value": v}))
                    .collect();
                r.set("Tags", Value::Array(list));
            }
            _ => r.assign_tags(tags),
        }
    }
}

/// Generated resource with `depends_on` and `attributes=resource_attributes`, then the
/// pass-through attributes set again (`set_resource_attribute`).
pub fn main_resource(
    logical_id: &str,
    resource_type: &str,
    depends_on: Option<&Value>,
    attributes: &Map<String, Value>,
) -> CfnResource {
    let mut r = CfnResource::with_attributes(logical_id, resource_type, attributes);
    r.depends_on = depends_on.cloned();
    for (k, v) in crate::model::passthrough(attributes) {
        r.set_attribute(&k, v);
    }
    r
}
