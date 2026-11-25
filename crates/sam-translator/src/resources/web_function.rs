//! `AWS::Serverless::WebFunction` (upstream `SamWebFunction` in `model/sam_resources.py`,
//! `LambdaWebFunction*` in `model/lambda_.py`, `model/region_utils.py`).

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;
use sam_template::intrinsics::is_intrinsic;
use serde_json::{json, Map, Value};

use crate::error::{Cause, TResult};
use crate::model::{pass, prop, CfnResource, Parsed, PropSpec, V};
use crate::policies::{self, docs, ResourcePolicies, RoleSpec};
use crate::pyrepr;
use crate::resources::function::{construct_tag_list, s3_location};
use crate::resources::ResourceKind;
use crate::translator::Ctx;
use crate::util::truthy;

static STR_OR_DICT: [V; 2] = [V::Str, V::Dict];
static LIST_OR_DICT: [V; 2] = [V::List, V::Dict];

const PROPS: &[PropSpec] = &[
    prop("FunctionName", false, V::OneOf(&STR_OR_DICT)),
    prop("Tags", false, V::Dict),
    prop("ReplicaRegions", false, V::OneOf(&LIST_OR_DICT)),
    pass("AuthType"),
    pass("Runtime"),
    pass("CodeUri"),
    pass("InlineCode"),
    pass("RevisionDescription"),
    pass("KmsKeyArn"),
    prop("ExecutionRoleArn", false, V::Str),
    prop("EnvironmentVariables", false, V::Dict),
    pass("EntryPoint"),
    pass("MaxConcurrencyPerEnvironment"),
    pass("EgressNetworkConnectorArn"),
    prop("Timeout", false, V::Int),
    pass("LoggingConfig"),
    pass("RevisionWeights"),
    pass("EndpointName"),
    pass("EndpointType"),
    pass("EndpointDescription"),
    pass("ScalingConfig"),
    pass("ThrottleConfig"),
    pass("AutoDeploymentMode"),
];

pub static KIND: ResourceKind = ResourceKind {
    resource_type: "AWS::Serverless::WebFunction",
    validate_setattr: true,
    properties: PROPS,
    translate,
    referable: &[],
};

const NETWORK_CONNECTOR_TYPES: &[&str] = &[
    "AWS::Serverless::NetworkConnector",
    "AWS::Lambda::NetworkConnector",
];

/// `region_utils.Region` members, in definition order.
const REGION_GROUPS: &[(&str, &[&str])] = &[
    ("US", &["us-east-1", "us-east-2", "us-west-1", "us-west-2"]),
    (
        "AP",
        &[
            "ap-south-1",
            "ap-northeast-1",
            "ap-northeast-2",
            "ap-northeast-3",
            "ap-southeast-1",
            "ap-southeast-2",
        ],
    ),
    ("CA", &["ca-central-1"]),
    (
        "EU",
        &[
            "eu-west-1",
            "eu-west-2",
            "eu-west-3",
            "eu-central-1",
            "eu-north-1",
        ],
    ),
    ("SA", &["sa-east-1"]),
    (
        "SPARSE_GLOBAL",
        &[
            "us-east-1",
            "eu-west-1",
            "eu-central-1",
            "ap-northeast-1",
            "ap-southeast-2",
            "sa-east-1",
            "ap-southeast-1",
        ],
    ),
];

// Python `re.match(r"^...$", s)`: `$` also matches before a trailing newline.
static ENV_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[a-zA-Z][a-zA-Z0-9_]*\n?\z").unwrap());
static CONNECTOR_ARN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\Aarn:[^:]+:lambda:[^:]*:[^:]*:network-connector:[^:]+:[^:]+\n?\z").unwrap()
});

fn err<T>(id: &str, msg: impl AsRef<str>) -> TResult<T> {
    Err(Cause::invalid_resource(id, msg.as_ref()).into())
}

/// Python `isinstance(v, int)` (bools included).
fn py_int(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) if !n.is_f64() => n.as_i64(),
        _ => None,
    }
}

/// `intrinsics_resolver.resolve_parameter_refs(self.<name>)` (in place, like upstream).
fn resolve_prop(f: &mut Parsed, name: &str, ctx: &Ctx<'_>) -> TResult<Value> {
    match f.props.get_mut(name) {
        Some(v) => ctx.intrinsics.resolve_parameter_refs(v),
        None => Ok(Value::Null),
    }
}

fn validate(f: &mut Parsed, ctx: &Ctx<'_>) -> TResult<()> {
    const MODES: &[&str] = &["LatestRevision", "Disabled"];
    let id = f.logical_id.clone();
    let mut auto_deploy = resolve_prop(f, "AutoDeploymentMode", ctx)?;
    if !truthy(&auto_deploy) {
        auto_deploy = json!("LatestRevision");
    }
    if is_intrinsic(&auto_deploy) {
        return err(
            &id,
            format!(
                "'AutoDeploymentMode' must resolve to one of {} at transform time; unresolved intrinsic functions are not supported because it is not passed through to CloudFormation.",
                pyrepr::repr_list(MODES)
            ),
        );
    }
    let auto_deploy = match auto_deploy.as_str() {
        Some(s) if MODES.contains(&s) => s.to_owned(),
        _ => {
            return err(
                &id,
                format!(
                    "'AutoDeploymentMode' must be one of {}, got '{}'.",
                    pyrepr::repr_list(MODES),
                    pyrepr::str_(&auto_deploy)
                ),
            )
        }
    };
    if !f.truthy("AuthType") {
        return err(
            &id,
            "'AuthType' is required. Specify 'IamAuth' (Lambda authorizes requests with SigV4/IAM) or 'ApplicationManaged' (the endpoint is public and your function handles authorization).",
        );
    }
    let mut endpoint_type = resolve_prop(f, "EndpointType", ctx)?;
    if !truthy(&endpoint_type) {
        endpoint_type = json!("HomeRegion");
    }
    let regional = endpoint_type
        .as_str()
        .filter(|s| ["MultiRegion", "PerRegion"].contains(s));
    let weights_set = f.truthy("RevisionWeights");
    if auto_deploy == "LatestRevision" && weights_set {
        return err(
            &id,
            "'RevisionWeights' cannot be specified when 'AutoDeploymentMode' is 'LatestRevision'.",
        );
    }
    if let Some(t) = regional {
        if auto_deploy != "Disabled" {
            return err(
                &id,
                format!("'AutoDeploymentMode' must be 'Disabled' when 'EndpointType' is '{t}'."),
            );
        }
    }
    if auto_deploy == "Disabled" && regional.is_none() && !weights_set {
        return err(
            &id,
            "'RevisionWeights' must be specified when 'AutoDeploymentMode' is 'Disabled'. Set 'AutoDeploymentMode' to 'LatestRevision' to route all traffic to the latest revision.",
        );
    }

    if let Some(t) = f.get("Timeout").and_then(py_int) {
        if !(3..=900).contains(&t) {
            return err(&id, "'Timeout' must be an integer between 3 and 900.");
        }
    }

    if weights_set {
        let rw = f.get("RevisionWeights").unwrap();
        let Some(m) = rw.as_object() else {
            return err(
                &id,
                "'RevisionWeights' must be a map of revision IDs to weights (e.g., {\"rev-id\": 100}).",
            );
        };
        if is_intrinsic(rw) {
            return err(
                &id,
                "'RevisionWeights' does not support top-level intrinsic functions; provide a map of revision IDs to weights (e.g., {\"rev-id\": 100}). Intrinsic functions may be used for individual weight values.",
            );
        }
        if let Some(nsk) = ctx.tctx.non_string_keys {
            if m.keys()
                .any(|k| nsk.contains(&["Resources", &id, "Properties", "RevisionWeights", k]))
            {
                return err(&id, "'RevisionWeights' keys must be revision ID strings.");
            }
        }
        for w in m.values() {
            match py_int(w) {
                None if !is_intrinsic(w) => {
                    return err(
                        &id,
                        "'RevisionWeights' values must be integers or intrinsic functions.",
                    )
                }
                Some(n) if !(1..=100).contains(&n) => {
                    return err(
                        &id,
                        format!(
                            "'RevisionWeights' values must be between 1 and 100, got {}.",
                            pyrepr::str_(w)
                        ),
                    )
                }
                _ => {}
            }
        }
        if m.len() > 2 {
            return err(&id, "'RevisionWeights' supports a maximum of 2 entries.");
        }
        let ints: Option<Vec<i64>> = m.values().map(py_int).collect();
        if let Some(ints) = ints {
            let total: i64 = ints.iter().sum();
            if total != 100 {
                return err(
                    &id,
                    format!("'RevisionWeights' values must sum to 100, got {total}."),
                );
            }
        }
    }

    if let Some(env) = f
        .get("EnvironmentVariables")
        .filter(|e| truthy(e) && !is_intrinsic(e))
        .and_then(Value::as_object)
    {
        for (k, v) in env {
            if !ENV_KEY.is_match(k) {
                return err(
                    &id,
                    format!("Environment variable key '{k}' must match pattern '^[a-zA-Z][a-zA-Z0-9_]*$'."),
                );
            }
            if let Some(s) = v.as_str() {
                if s.is_empty() {
                    return err(
                        &id,
                        format!("Environment variable '{k}' value must not be empty."),
                    );
                }
                if s.chars().count() > 4096 {
                    return err(
                        &id,
                        format!("Environment variable '{k}' value exceeds maximum length of 4096 characters."),
                    );
                }
            }
        }
    }

    // `_validate_egress_network_connector_arn`.
    if let Some(v) = f
        .get("EgressNetworkConnectorArn")
        .filter(|v| !is_intrinsic(v))
    {
        if !v.as_str().is_some_and(|s| CONNECTOR_ARN.is_match(s)) {
            return err(
                &id,
                format!(
                    "'EgressNetworkConnectorArn' must be a version-qualified network-connector ARN ('arn:<partition>:lambda:<region>:<account>:network-connector:<name>:<version>', e.g. the connector's LatestVersionArn), got {}.",
                    pyrepr::repr(v)
                ),
            );
        }
    }
    Ok(())
}

/// `_parse_ref_or_get_att`.
fn parse_ref_or_get_att(v: &Value) -> Option<(String, Option<String>)> {
    if !is_intrinsic(v) {
        return None;
    }
    if let Some(t) = v.get("Ref") {
        return t.as_str().map(|t| (t.to_owned(), None));
    }
    let parts: Vec<Value> = match v.get("Fn::GetAtt")? {
        Value::String(s) => s.splitn(2, '.').map(Value::from).collect(),
        Value::Array(a) => a.clone(),
        _ => return None,
    };
    match parts.as_slice() {
        [Value::String(a), Value::String(b)] => Some((a.clone(), Some(b.clone()))),
        _ => None,
    }
}

/// `_validate_egress_network_connector_reference`.
fn validate_connector_reference(f: &Parsed, ctx: &Ctx<'_>) -> TResult<()> {
    let Some((target, attribute)) = f
        .get("EgressNetworkConnectorArn")
        .and_then(parse_ref_or_get_att)
    else {
        return Ok(());
    };
    let Some(connector) = ctx.output_resource(&target).filter(|c| c.is_object()) else {
        return Ok(());
    };
    if !connector
        .get("Type")
        .and_then(Value::as_str)
        .is_some_and(|t| NETWORK_CONNECTOR_TYPES.contains(&t))
    {
        return Ok(());
    }
    if attribute.as_deref() != Some("LatestVersionArn") {
        let used = match &attribute {
            None => format!("!Ref {target}"),
            Some(a) => format!("!GetAtt {target}.{a}"),
        };
        return err(
            &f.logical_id,
            format!(
                "'EgressNetworkConnectorArn' must be a version-qualified network-connector ARN; {used} doesn't return one. Use !GetAtt {target}.LatestVersionArn instead."
            ),
        );
    }
    Ok(())
}

/// `_construct_function_name`.
fn function_name(f: &Parsed) -> Value {
    if let Some(n) = f.get("FunctionName").filter(|n| truthy(n)) {
        return n.clone();
    }
    let bounded: String = f.logical_id.chars().take(64 - 8 - 1).collect();
    json!({"Fn::Sub": [format!("{bounded}-${{StackIdSuffix}}"), {"StackIdSuffix": {"Fn::Select": [0,
        {"Fn::Split": ["-", {"Fn::Select": [2, {"Fn::Split": ["/", {"Ref": "AWS::StackId"}]}]}]}]}}]})
}

/// `_construct_code_config`.
fn code_config(f: &Parsed) -> TResult<Value> {
    if f.get("CodeUri").is_some() && f.get("InlineCode").is_some() {
        return err(
            &f.logical_id,
            "Only one of 'InlineCode' or 'CodeUri' can be set.",
        );
    }
    if let Some(uri) = f.get("CodeUri").filter(|u| truthy(u)) {
        let loc = s3_location(uri, &f.logical_id, "CodeUri")?;
        let mut code = Map::new();
        code.insert("Bucket".into(), loc["S3Bucket"].clone());
        code.insert("Key".into(), loc["S3Key"].clone());
        if let Some(v) = loc.get("S3ObjectVersion") {
            code.insert("VersionId".into(), v.clone());
        }
        return Ok(Value::Object(code));
    }
    if f.truthy("InlineCode") {
        return err(
            &f.logical_id,
            "'InlineCode' is not yet supported for 'AWS::Serverless::WebFunction'. Please use 'CodeUri' instead.",
        );
    }
    err(
        &f.logical_id,
        "Either 'InlineCode' or 'CodeUri' must be set.",
    )
}

/// `_construct_service_config`.
fn service_config(f: &Parsed, execution_role_arn: Value) -> TResult<Value> {
    let mut sc = Map::new();
    sc.insert("ExecutionRoleArn".into(), execution_role_arn);
    let env = f.get("EnvironmentVariables").filter(|e| truthy(e));
    let entry_point = f.get("EntryPoint").filter(|e| truthy(e));
    if let Some(env) = env.filter(|e| is_intrinsic(e)) {
        if entry_point.is_some() {
            return err(
                &f.logical_id,
                "'EntryPoint' cannot be used when 'EnvironmentVariables' is an intrinsic function.",
            );
        }
        sc.insert("EnvironmentVariables".into(), env.clone());
    } else {
        let mut vars = env.and_then(Value::as_object).cloned().unwrap_or_default();
        for v in vars.values_mut() {
            match v {
                Value::Bool(b) => *v = json!(if *b { "true" } else { "false" }),
                Value::Number(_) => *v = Value::from(pyrepr::str_(v)),
                _ => {}
            }
        }
        if let Some(e) = entry_point {
            vars.insert("AWS_LAMBDA_NODEJS_ENTRYPOINT".into(), e.clone());
        }
        if !vars.is_empty() {
            sc.insert("EnvironmentVariables".into(), Value::Object(vars));
        }
    }
    if let Some(l) = f.get("LoggingConfig").filter(|l| truthy(l)) {
        sc.insert("TelemetryConfig".into(), json!({"LoggingConfig": l}));
    }
    for k in ["MaxConcurrencyPerEnvironment", "EgressNetworkConnectorArn"] {
        if let Some(v) = f.get(k) {
            sc.insert(k.into(), v.clone());
        }
    }
    sc.insert(
        "TimeoutSeconds".into(),
        f.get("Timeout")
            .filter(|t| truthy(t))
            .cloned()
            .unwrap_or(json!(30)),
    );
    Ok(Value::Object(sc))
}

/// `_expand_regions`.
fn expand_regions(id: &str, keys: &[String]) -> TResult<BTreeSet<String>> {
    let mut regions = BTreeSet::new();
    let mut stack: Vec<String> = keys.to_vec();
    while let Some(key) = stack.pop() {
        let upper = key.to_uppercase();
        if upper == "ALL_STANDARD" {
            for (_, members) in REGION_GROUPS {
                regions.extend(members.iter().map(|r| (*r).to_owned()));
            }
            continue;
        }
        if let Some((_, members)) = REGION_GROUPS.iter().find(|(k, _)| *k == upper) {
            stack.extend(members.iter().map(|r| (*r).to_owned()));
            continue;
        }
        if key.contains('-') {
            regions.insert(key);
            continue;
        }
        return err(id, format!("Unknown region key or code: '{key}'."));
    }
    Ok(regions)
}

fn split_strings(items: &[Value]) -> (Vec<String>, Vec<Value>) {
    let strings = items
        .iter()
        .filter_map(|r| r.as_str().map(str::to_owned))
        .collect();
    let others = items.iter().filter(|r| !r.is_string()).cloned().collect();
    (strings, others)
}

/// `_construct_region_list`.
fn region_list(f: &Parsed) -> TResult<Option<Value>> {
    let id = &f.logical_id;
    let Some(replica) = f.get("ReplicaRegions") else {
        return Ok(None);
    };
    if is_intrinsic(replica) {
        return Ok(Some(replica.clone()));
    }
    let to_list = |set: BTreeSet<String>, rest: Vec<Value>| {
        let mut out: Vec<Value> = set.into_iter().map(Value::from).collect();
        out.extend(rest);
        Value::Array(out)
    };
    if let Some(items) = replica.as_array() {
        let (strings, others) = split_strings(items);
        let expanded = if strings.is_empty() {
            BTreeSet::new()
        } else {
            expand_regions(id, &strings)?
        };
        return Ok(Some(to_list(expanded, others)));
    }
    let m = replica.as_object().unwrap();
    let or_empty = |k: &str| m.get(k).filter(|v| truthy(v)).cloned().unwrap_or(json!([]));
    let include = or_empty("IncludeRegions");
    let exclude = or_empty("ExcludeRegions");
    let mut unknown: Vec<String> = m
        .keys()
        .filter(|k| *k != "IncludeRegions" && *k != "ExcludeRegions")
        .cloned()
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        return err(
            id,
            format!(
                "'ReplicaRegions' contains unrecognized keys: {}. Valid keys are: IncludeRegions, ExcludeRegions.",
                pyrepr::repr_list(&unknown)
            ),
        );
    }
    if truthy(&exclude) && !truthy(&include) {
        return err(
            id,
            "'ExcludeRegions' requires 'IncludeRegions' to also be specified in 'ReplicaRegions'.",
        );
    }
    if is_intrinsic(&include) || is_intrinsic(&exclude) {
        return err(
            id,
            "'IncludeRegions' and 'ExcludeRegions' do not support top-level intrinsic functions.",
        );
    }
    for (key, value) in [("IncludeRegions", &include), ("ExcludeRegions", &exclude)] {
        if !value.is_array() {
            return err(id, format!("'ReplicaRegions.{key}' must be a list."));
        }
    }
    let (inc_strings, inc_intrinsics) = split_strings(include.as_array().unwrap());
    let (exc_strings, exc_intrinsics) = split_strings(exclude.as_array().unwrap());
    if !exc_intrinsics.is_empty() {
        return err(
            id,
            "'ExcludeRegions' does not support intrinsic functions in entries.",
        );
    }
    if !exc_strings.is_empty() && !inc_intrinsics.is_empty() {
        return err(
            id,
            "'ExcludeRegions' cannot be used when 'IncludeRegions' contains intrinsic functions, because the exclusion cannot be applied to an intrinsic value at transform time.",
        );
    }
    let included = if inc_strings.is_empty() {
        BTreeSet::new()
    } else {
        expand_regions(id, &inc_strings)?
    };
    let excluded = if exc_strings.is_empty() {
        BTreeSet::new()
    } else {
        expand_regions(id, &exc_strings)?
    };
    Ok(Some(to_list(
        included.difference(&excluded).cloned().collect(),
        inc_intrinsics,
    )))
}

fn translate(f: &mut Parsed, ctx: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    validate(f, ctx)?;
    validate_connector_reference(f, ctx)?;
    let id = f.logical_id.clone();
    let passthrough = f.passthrough_attributes();
    let mut resources = Vec::new();

    let execution_role_arn = match f.get("ExecutionRoleArn") {
        Some(arn) => arn.clone(),
        None => {
            let role = policies::construct_role(
                RoleSpec {
                    resource_logical_id: &id,
                    attributes: passthrough.clone(),
                    assume_role_policy_document: docs::lambda_assume_role_policy(),
                    policies: ResourcePolicies::new(None, false)?,
                    managed_policy_arns: vec![Value::from(format!(
                        "arn:{}:iam::aws:policy/service-role/AWSLambdaBasicExecutionRole",
                        ctx.partition
                    ))],
                    policy_documents: vec![],
                    role_path: None,
                    permissions_boundary: None,
                    tags: Some(construct_tag_list(&id, f.get("Tags"))?),
                },
                ctx,
            )?;
            let arn = role.get_att("Arn");
            resources.push(role);
            arn
        }
    };

    let mut function = CfnResource::with_attributes(&id, "AWS::Lambda::WebFunction", &f.attributes);
    function.depends_on = f.depends_on.clone();
    function.set("FunctionName", function_name(f));
    function.set("Tags", construct_tag_list(&id, f.get("Tags"))?);

    let mut rev_attrs = passthrough.clone();
    rev_attrs
        .entry("UpdateReplacePolicy")
        .or_insert_with(|| json!("Retain"));
    let mut revision = CfnResource::with_attributes(
        format!("{id}Revision"),
        "AWS::Lambda::WebFunctionRevision",
        &rev_attrs,
    );
    revision.set("FunctionName", function.ref_());
    revision.set("Description", f.get("RevisionDescription").cloned());
    revision.set("KmsKeyArn", f.get("KmsKeyArn").cloned());
    let s3 = code_config(f)?;
    let Some(runtime) = f.get("Runtime").cloned() else {
        return err(&id, "'Runtime' is required.");
    };
    revision.set(
        "BuildConfig",
        json!({"CodeConfig": {"S3Object": s3}, "RuntimeConfig": {"Runtime": runtime}}),
    );
    revision.set("ServiceConfig", service_config(f, execution_role_arn)?);
    revision.depends_on = Some(json!([id]));

    let mut endpoint = CfnResource::with_attributes(
        format!("{id}Endpoint"),
        "AWS::Lambda::WebFunctionEndpoint",
        &passthrough,
    );
    endpoint.set("FunctionName", function.ref_());
    endpoint.set(
        "EndpointName",
        f.get("EndpointName")
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or(json!("prod")),
    );
    endpoint.set(
        "EndpointType",
        f.get("EndpointType")
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or(json!("HomeRegion")),
    );
    endpoint.set("AuthType", f.get("AuthType").cloned());
    let weights = match f.get("RevisionWeights").filter(|w| truthy(w)) {
        Some(Value::Object(m)) => m
            .iter()
            .map(|(k, w)| json!({"RevisionId": k, "Weight": w}))
            .collect(),
        _ => vec![json!({"RevisionId": revision.get_att("RevisionId"), "Weight": 100})],
    };
    endpoint.set("RevisionWeights", Value::Array(weights));
    endpoint.set("Regions", region_list(f)?);
    endpoint.set("Description", f.get("EndpointDescription").cloned());
    endpoint.set("ScalingConfig", f.get("ScalingConfig").cloned());
    endpoint.set("ThrottleConfig", f.get("ThrottleConfig").cloned());
    endpoint.depends_on = Some(json!([id, revision.logical_id]));

    resources.push(function);
    resources.push(revision);
    resources.push(endpoint);
    Ok(resources)
}
