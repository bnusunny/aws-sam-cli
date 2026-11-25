//! `PolicyTemplatesForResourcePlugin` and the policy template processor (upstream
//! `plugins/policies/policy_templates_plugin.py`, `policy_template_processor/*`).

use std::sync::LazyLock;

use serde_json::{Map, Value};

use crate::error::{Cause, TResult};
use crate::intrinsics::IntrinsicsResolver;
use crate::policies::{PolicyKind, ResourcePolicies};

const PREFIX: &str = "___SAM_POLICY_PARAMETER_";

static TEMPLATES: LazyLock<Map<String, Value>> = LazyLock::new(|| {
    let v: Value = serde_json::from_str(include_str!("../../data/policy_templates.json"))
        .expect("bundled policy_templates.json");
    v["Templates"].as_object().cloned().unwrap_or_default()
});

/// `PolicyTemplatesProcessor.has`.
pub fn has(name: &str) -> bool {
    TEMPLATES.contains_key(name)
}

fn disambiguate(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut c: Map<String, Value> = m
                .iter()
                .map(|(k, x)| (k.clone(), disambiguate(x)))
                .collect();
            if let Some(Value::String(r)) = c.get("Ref") {
                let r = format!("{PREFIX}{r}");
                c.insert("Ref".into(), Value::from(r));
            }
            Value::Object(c)
        }
        Value::Array(a) => Value::Array(a.iter().map(disambiguate).collect()),
        other => other.clone(),
    }
}

/// `_process_policy_template`.
fn convert(logical_id: &str, data: &Value) -> TResult<Value> {
    let (name, params) = data
        .as_object()
        .and_then(|m| m.iter().next())
        .expect("a policy template");
    let template = &TEMPLATES[name];
    let Some(values) = params.as_object() else {
        return Err(Cause::invalid_resource(
            logical_id,
            &format!("Must specify valid parameter values for policy template '{name}'"),
        )
        .into());
    };
    let declared = template
        .get("Parameters")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    // Python iterates a set here; sorted for a deterministic message.
    let mut missing: Vec<&String> = declared
        .keys()
        .filter(|k| !values.contains_key(*k))
        .collect();
    missing.sort();
    if !missing.is_empty() {
        return Err(Cause::invalid_resource(
            logical_id,
            &format!(
                "Following required parameters of template '{name}' don't have values: {}",
                crate::pyrepr::repr_list(&missing)
            ),
        )
        .into());
    }
    let necessary: Map<String, Value> = values
        .iter()
        .filter(|(k, _)| declared.contains_key(*k))
        .map(|(k, v)| (format!("{PREFIX}{k}"), v.clone()))
        .collect();
    let resolver = IntrinsicsResolver::ref_only(necessary);
    let mut def = disambiguate(
        template
            .get("Definition")
            .unwrap_or(&Value::Object(Map::new())),
    );
    resolver.resolve_parameter_refs(&mut def)
}

/// `on_before_transform_resource` for `AWS::Serverless::Function` / `StateMachine`.
pub fn on_before_transform_resource(
    logical_id: &str,
    resource_type: &str,
    props: &mut Map<String, Value>,
) -> TResult<()> {
    if !matches!(
        resource_type,
        "AWS::Serverless::Function" | "AWS::Serverless::StateMachine"
    ) {
        return Ok(());
    }
    let policies = ResourcePolicies::new(props.get("Policies"), true)?;
    if policies.entries.is_empty() {
        return Ok(());
    }
    let mut result = Vec::new();
    for (data, kind) in policies.entries {
        if kind != PolicyKind::Template {
            result.push(data);
            continue;
        }
        if sam_template::intrinsics::is_intrinsic_if(&data) {
            let items = data["Fn::If"].as_array().unwrap();
            let branch = |v: &Value| -> TResult<Value> {
                if sam_template::intrinsics::is_intrinsic_no_value(v) {
                    Ok(v.clone())
                } else {
                    convert(logical_id, v)
                }
            };
            result.push(serde_json::json!({"Fn::If": [items[0].clone(), branch(&items[1])?, branch(&items[2])?]}));
            continue;
        }
        result.push(convert(logical_id, &data)?);
    }
    props.insert("Policies".into(), Value::Array(result));
    Ok(())
}
