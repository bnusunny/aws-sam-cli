//! `AWS::Serverless::StateMachine` (upstream `model/sam_resources.py::SamStateMachine`,
//! `model/stepfunctions/generators.py::StateMachineGenerator`).

use std::sync::LazyLock;

use regex::Regex;
use sam_template::intrinsics::is_intrinsic;
use sam_template::pyjson::{self, DumpOptions};
use serde_json::{json, Map, Value};

use crate::error::{Cause, Error, TResult};
use crate::model::{
    pass, prop, prop_strict, propagate_tags, tag_list, CfnResource, Parsed, PropSpec, V,
};
use crate::policies::{self, docs, ResourcePolicies, RoleSpec};
use crate::pyrepr;
use crate::resources::function::parse_s3_uri;
use crate::resources::state_machine_events::{self as events, Target};
use crate::resources::ResourceKind;
use crate::translator::Ctx;
use crate::util::truthy;

static STR_OR_DICT: [V; 2] = [V::Str, V::Dict];
// one_of(IS_STR, IS_DICT, IS_DICT), as upstream spells it.
static POLICY_ITEM: [V; 3] = [V::Str, V::Dict, V::Dict];
static POLICY_ITEM_V: V = V::OneOf(&POLICY_ITEM);
static POLICIES: [V; 2] = [V::Str, V::ListOf(&POLICY_ITEM_V)];

const PROPS: &[PropSpec] = &[
    prop("Definition", false, V::Dict),
    prop("DefinitionUri", false, V::OneOf(&STR_OR_DICT)),
    prop("Logging", false, V::Dict),
    prop("Role", false, V::Str),
    pass("RolePath"),
    prop("DefinitionSubstitutions", false, V::Dict),
    prop("Events", false, V::DictOf(&V::Str, &V::Dict)),
    prop("Name", false, V::Str),
    prop("Type", false, V::Str),
    prop("Tags", false, V::Dict),
    prop("PropagateTags", false, V::Bool),
    prop("Policies", false, V::OneOf(&POLICIES)),
    prop("Tracing", false, V::Dict),
    prop("PermissionsBoundary", false, V::Str),
    pass("AutoPublishAlias"),
    pass("DeploymentPreference"),
    prop_strict("UseAliasAsEventTarget", false, V::Bool),
];

pub static KIND: ResourceKind = ResourceKind {
    resource_type: "AWS::Serverless::StateMachine",
    validate_setattr: true,
    properties: PROPS,
    translate,
    referable: &[],
};

fn err<T>(id: &str, msg: &str) -> TResult<T> {
    Err(Cause::invalid_resource(id, msg).into())
}

fn get(p: &Parsed, name: &str) -> Option<Value> {
    p.get(name).cloned()
}

/// `_construct_tag_list`: the SAM tag first, then the user's.
fn construct_tag_list(p: &Parsed) -> Value {
    let mut list = vec![json!({"Key": "stateMachine:createdBy", "Value": "SAM"})];
    list.extend(tag_list(p.get("Tags").and_then(Value::as_object)));
    Value::Array(list)
}

static DYNAMIC_REFERENCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\{\{resolve:[a-z-]+:.+\}\}\n?$").unwrap());

/// `is_dynamic_reference`.
fn is_dynamic_reference(v: &Value) -> bool {
    v.as_str().is_some_and(|s| DYNAMIC_REFERENCE.is_match(s))
}

/// `_replace_dynamic_values_with_substitutions`: visits keys in sorted order (list
/// items by index), replacing every intrinsic or dynamic reference with
/// `${definition_substitution_N}`.
fn replace_dynamic_values(v: &mut Value, counter: &mut usize, subs: &mut Map<String, Value>) {
    let mut visit = |child: &mut Value| {
        if is_intrinsic(child) || is_dynamic_reference(child) {
            subs.insert(
                format!("definition_substitution_{counter}"),
                std::mem::replace(
                    child,
                    Value::from(format!("${{definition_substitution_{counter}}}")),
                ),
            );
            *counter += 1;
        } else if child.is_object() || child.is_array() {
            replace_dynamic_values(child, counter, subs);
        }
    };
    match v {
        Value::Object(m) => {
            let mut keys: Vec<String> = m.keys().cloned().collect();
            keys.sort();
            for k in keys {
                visit(m.get_mut(&k).unwrap());
            }
        }
        Value::Array(a) => a.iter_mut().for_each(visit),
        _ => {}
    }
}

/// `_build_definition_string`: `json.dumps(sort_keys=True, indent=4,
/// separators=(",", ": "))` split into lines and joined with `Fn::Join`.
fn definition_string(definition: &Value) -> Value {
    let opts = DumpOptions {
        sort_keys: true,
        indent: Some("    ".into()),
        separators: Some((",".into(), ": ".into())),
        ..DumpOptions::default()
    };
    let text = pyjson::dumps(definition, &opts);
    let lines: Vec<Value> = text.split('\n').map(Value::from).collect();
    json!({"Fn::Join": ["\n", lines]})
}

/// `_construct_definition_uri`.
fn definition_s3_location(p: &Parsed) -> TResult<Value> {
    let id = &p.logical_id;
    let uri = p.get("DefinitionUri").unwrap();
    let (bucket, key, version) = match uri {
        Value::Object(m) => {
            if !m.get("Bucket").is_some_and(truthy) || !m.get("Key").is_some_and(truthy) {
                return err(
                    id,
                    "'DefinitionUri' requires Bucket and Key properties to be specified.",
                );
            }
            (
                m["Bucket"].clone(),
                m["Key"].clone(),
                m.get("Version").cloned(),
            )
        }
        other => {
            let Some((b, k, v)) = other.as_str().and_then(parse_s3_uri) else {
                return err(
                    id,
                    "'DefinitionUri' is not a valid S3 Uri of the form 's3://bucket/key' with optional versionId query parameter.",
                );
            };
            (Value::from(b), Value::from(k), v.map(Value::from))
        }
    };
    let mut loc = Map::new();
    loc.insert("Bucket".into(), bucket);
    loc.insert("Key".into(), key);
    if let Some(v) = version {
        loc.insert("Version".into(), v);
    }
    Ok(Value::Object(loc))
}

/// `_construct_role`.
fn construct_role(p: &Parsed, ctx: &mut Ctx<'_>) -> TResult<CfnResource> {
    let mut list = match p.get("Policies").filter(|v| truthy(v)) {
        Some(Value::Array(a)) => a.clone(),
        Some(other) => vec![other.clone()],
        None => vec![],
    };
    if p.get("Tracing").and_then(|t| t.get("Enabled")) == Some(&Value::Bool(true)) {
        list.push(Value::from(if ctx.partition == "aws" {
            "AWSXrayWriteOnlyAccess"
        } else {
            "AWSXRayDaemonWriteAccess"
        }));
    }
    // No policy templates in the "core": the plugin already expanded them.
    let policies = ResourcePolicies::new(Some(&Value::Array(list)), false)?;
    policies::construct_role(
        RoleSpec {
            resource_logical_id: &p.logical_id,
            attributes: p.passthrough_attributes(),
            assume_role_policy_document: docs::assume_role_for("states.amazonaws.com"),
            policies,
            managed_policy_arns: vec![],
            policy_documents: vec![],
            role_path: get(p, "RolePath"),
            permissions_boundary: get(p, "PermissionsBoundary"),
            tags: Some(construct_tag_list(p)),
        },
        ctx,
    )
}

/// `_construct_version`.
fn construct_version(p: &Parsed, sm: &CfnResource) -> CfnResource {
    let mut attrs = p.passthrough_attributes();
    for a in ["DeletionPolicy", "UpdateReplacePolicy"] {
        attrs.entry(a).or_insert_with(|| Value::from("Retain"));
    }
    let mut v = CfnResource::with_attributes(
        format!("{}Version", p.logical_id),
        "AWS::StepFunctions::StateMachineVersion",
        &attrs,
    );
    v.set("StateMachineArn", sm.ref_());
    v.set(
        "StateMachineRevisionId",
        sm.get_att("StateMachineRevisionId"),
    );
    v
}

/// `_construct_alias`.
fn construct_alias(p: &Parsed, version: &CfnResource) -> TResult<CfnResource> {
    let name = p.get("AutoPublishAlias").cloned().unwrap_or(Value::Null);
    // `Resource.__init__` validates the f-string id.
    let alias_id = format!("{}Alias{}", p.logical_id, pyrepr::str_(&name));
    crate::model::validate_logical_id(&alias_id)?;
    let mut a = CfnResource::with_attributes(
        alias_id,
        "AWS::StepFunctions::StateMachineAlias",
        &p.passthrough_attributes(),
    );
    a.set("Name", name);
    let mut dp = match p.get("DeploymentPreference").filter(|v| truthy(v)) {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::from_iter([("Type".to_owned(), Value::from("ALL_AT_ONCE"))]),
    };
    dp.insert("StateMachineVersionArn".into(), version.ref_());
    a.set("DeploymentPreference", Value::Object(dp));
    Ok(a)
}

/// `resources_to_link` (`_event_resources_to_link`): event id -> linked resources.
fn link_events(p: &Parsed, ctx: &Ctx<'_>) -> TResult<Map<String, Value>> {
    let mut out = Map::new();
    let Some(Value::Object(evs)) = p.get("Events").filter(|e| truthy(e)) else {
        return Ok(out);
    };
    for (event_id, event) in evs {
        let linked = events::from_dict(&p.logical_id, event_id, event).and_then(|(kind, ev)| {
            match kind.link {
                Some(link) => link(&ev, ctx),
                None => Ok(Map::new()),
            }
        });
        // `except InvalidEventException as e: raise InvalidResourceException(...)`.
        let linked = linked.map_err(|e| match e {
            Error::Cause(c) if c.is_event() => Error::Cause(c.into_resource(&p.logical_id)),
            other => other,
        })?;
        out.insert(event_id.clone(), Value::Object(linked));
    }
    Ok(out)
}

fn translate(p: &mut Parsed, ctx: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    let mut linked = link_events(p, ctx)?;
    let id = p.logical_id.clone();
    let mut sm =
        CfnResource::with_attributes(&id, "AWS::StepFunctions::StateMachine", &p.attributes);
    sm.depends_on = p.depends_on.clone();

    let mut substitutions = p
        .get("DefinitionSubstitutions")
        .filter(|v| truthy(v))
        .cloned();
    if p.truthy("Definition") && p.truthy("DefinitionUri") {
        return err(
            &id,
            "Specify either 'Definition' or 'DefinitionUri' property and not both.",
        );
    }
    if p.truthy("Definition") {
        let mut definition = p.get("Definition").unwrap().clone();
        let mut new = Map::new();
        replace_dynamic_values(&mut definition, &mut 1, &mut new);
        if !new.is_empty() {
            match &mut substitutions {
                Some(Value::Object(s)) => s.extend(new),
                _ => substitutions = Some(Value::Object(new)),
            }
        }
        sm.set("DefinitionString", definition_string(&definition));
    } else if p.truthy("DefinitionUri") {
        sm.set("DefinitionS3Location", definition_s3_location(p)?);
    } else {
        return err(
            &id,
            "Either 'Definition' or 'DefinitionUri' property must be specified.",
        );
    }
    sm.set("DefinitionSubstitutions", substitutions);

    let mut resources = vec![];
    if p.truthy("Role") && p.truthy("Policies") {
        return err(
            &id,
            "Specify either 'Role' or 'Policies' (but not both at the same time) or neither of them",
        );
    }
    let role = if p.truthy("Role") {
        sm.set("RoleArn", get(p, "Role"));
        None
    } else {
        let role = construct_role(p, ctx)?;
        sm.set("RoleArn", role.get_att("Arn"));
        Some(role)
    };
    sm.set("StateMachineName", get(p, "Name"));
    sm.set("StateMachineType", get(p, "Type"));
    sm.set("LoggingConfiguration", get(p, "Logging"));
    sm.set("TracingConfiguration", get(p, "Tracing"));
    sm.set("Tags", construct_tag_list(p));

    // `_generate_managed_traffic_shifting_resources`.
    let auto_publish = p.truthy("AutoPublishAlias");
    let use_alias = p.truthy("UseAliasAsEventTarget");
    if !auto_publish && use_alias {
        return err(
            &id,
            "'UseAliasAsEventTarget' requires 'AutoPublishAlias' property to be specified.",
        );
    }
    if !auto_publish && p.truthy("DeploymentPreference") {
        return err(
            &id,
            "'DeploymentPreference' requires 'AutoPublishAlias' property to be specified.",
        );
    }
    let mut shifting = vec![];
    let mut alias_target = None;
    if auto_publish {
        let version = construct_version(p, &sm);
        let alias = construct_alias(p, &version)?;
        alias_target = Some((alias.logical_id.clone(), alias.ref_()));
        shifting.push(version);
        shifting.push(alias);
    }

    // `_generate_event_resources`.
    let (target_id, arn) = match (use_alias, alias_target) {
        (true, Some(a)) => a,
        _ => (id.clone(), sm.ref_()),
    };
    let target = Target {
        logical_id: target_id,
        arn,
        passthrough_attributes: p.passthrough_attributes(),
        condition: p.condition().cloned(),
    };
    let mut event_resources = vec![];
    if let Some(Value::Object(evs)) = p.get("Events").filter(|e| truthy(e)) {
        for (event_id, event) in evs {
            let (kind, mut parsed) = events::from_dict(&id, event_id, event)?;
            let args = events::Args {
                permissions_boundary: p.get("PermissionsBoundary"),
                linked: match linked.remove(event_id) {
                    Some(Value::Object(m)) => m,
                    _ => Map::new(),
                },
            };
            event_resources.extend((kind.translate)(&mut parsed, &target, &args, ctx)?);
        }
    }

    resources.push(sm);
    resources.extend(role);
    resources.extend(shifting);
    resources.extend(event_resources);
    propagate_tags(&mut resources, p.get("Tags"), p.get("PropagateTags"));
    Ok(resources)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substitutions_follow_sorted_paths() {
        let mut d = json!({
            "b": {"Ref": "X"},
            "a": [{"Fn::GetAtt": ["F", "Arn"]}, "{{resolve:ssm:p}}", "plain"],
        });
        let mut subs = Map::new();
        replace_dynamic_values(&mut d, &mut 1, &mut subs);
        assert_eq!(
            d,
            json!({
                "a": ["${definition_substitution_1}", "${definition_substitution_2}", "plain"],
                "b": "${definition_substitution_3}",
            })
        );
        assert_eq!(subs["definition_substitution_3"], json!({"Ref": "X"}));
        assert_eq!(
            subs["definition_substitution_2"],
            json!("{{resolve:ssm:p}}")
        );
    }

    #[test]
    fn dynamic_reference_pattern() {
        assert!(is_dynamic_reference(&json!(
            "{{resolve:secretsmanager:a:b}}"
        )));
        assert!(!is_dynamic_reference(&json!("x{{resolve:ssm:a}}")));
        assert!(!is_dynamic_reference(&json!("{{resolve:SSM:a}}")));
    }
}
