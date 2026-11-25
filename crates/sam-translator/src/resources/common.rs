//! Helpers shared by the SAM resource types of this module (upstream `SamResourceMacro`
//! methods and `internal/intrinsics.py`).

use serde_json::{json, Map, Value};

use crate::error::{Cause, TResult};
use crate::model::tag_list;
use crate::translator::Ctx;
use crate::util::truthy;

pub const SAM_TAG_KEY: &str = "lambda:createdBy";
pub const SAR_APP_KEY: &str = "serverlessrepo:applicationId";
pub const SAR_SEMVER_KEY: &str = "serverlessrepo:semanticVersion";

/// `SamResourceMacro._construct_tag_list(tags, additional_tags)`.
pub fn construct_tag_list(
    id: &str,
    tags: Option<&Value>,
    additional: Option<&Map<String, Value>>,
) -> TResult<Value> {
    let empty = Map::new();
    let t = tags
        .filter(|t| truthy(t))
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    for reserved in [SAM_TAG_KEY, SAR_APP_KEY, SAR_SEMVER_KEY] {
        if t.contains_key(reserved) {
            return Err(Cause::invalid_resource(
                id,
                &format!(
                    "{reserved} is a reserved Tag key name and cannot be set on your resource. Please change the tag key in the input."
                ),
            )
            .into());
        }
    }
    let mut list = vec![json!({"Key": SAM_TAG_KEY, "Value": "SAM"})];
    list.extend(tag_list(additional));
    list.extend(tag_list(tags.and_then(Value::as_object)));
    Ok(Value::Array(list))
}

/// `resolve_string_parameter_in_resource(logical_id, resolver, value, name)`.
pub fn resolve_string_parameter(
    id: &str,
    ctx: &Ctx<'_>,
    value: Option<&Value>,
    name: &str,
) -> TResult<Option<Value>> {
    let Some(v) = value.filter(|v| truthy(v)) else {
        return Ok(value.cloned());
    };
    let resolved = ctx.intrinsics.resolved(v)?;
    if !resolved.is_string() && !resolved.is_object() {
        return Err(Cause::invalid_resource(
            id,
            &format!("Could not resolve parameter for '{name}' or parameter is not a String."),
        )
        .into());
    }
    Ok(Some(resolved))
}
