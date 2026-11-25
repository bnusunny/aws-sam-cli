//! `AWS::Serverless::Function` (upstream `model/sam_resources.py::SamFunction`).

use std::sync::LazyLock;

use regex::Regex;
use sam_template::intrinsics::{is_intrinsic, is_intrinsic_if, is_intrinsic_no_value};
use sam_template::logical_id::LogicalIdGenerator;
use serde_json::{json, Map, Value};

use crate::error::{Cause, Error, TResult};
use crate::eventsources::{self, EventCtx, FunctionTarget};
use crate::model::{
    expect, pass, prop, prop_strict, propagate_tags, tag_list, At, CfnResource, Expected, Parsed,
    PropSpec, V,
};
use crate::policies::{self, docs, ResourcePolicies, RoleSpec};
use crate::pyrepr;
use crate::resources::ResourceKind;
use crate::translator::Ctx;
use crate::util::{truthy, truthy_opt};

const ZIP: &str = "Zip";
const IMAGE: &str = "Image";
const CONDITION_CHAR_LIMIT: usize = 255;

static STR_OR_DICT: [V; 2] = [V::Str, V::Dict];
static STR_ONLY: [V; 1] = [V::Str];
static STR_OR_DICT_V: V = V::OneOf(&STR_OR_DICT);
static POLICIES: [V; 3] = [V::Str, V::Dict, V::ListOf(&STR_OR_DICT_V)];
static DICT_OR_STR: [V; 2] = [V::Dict, V::Str];

const PROPS: &[PropSpec] = &[
    prop("FunctionName", false, V::OneOf(&STR_OR_DICT)),
    pass("Handler"),
    pass("Runtime"),
    pass("CodeUri"),
    pass("ImageUri"),
    pass("PackageType"),
    pass("InlineCode"),
    prop("DeadLetterQueue", false, V::Dict),
    pass("Description"),
    pass("MemorySize"),
    pass("Timeout"),
    pass("VpcConfig"),
    prop("Role", false, V::Str),
    prop("AssumeRolePolicyDocument", false, V::Dict),
    prop("Policies", false, V::OneOf(&POLICIES)),
    pass("RolePath"),
    prop("PermissionsBoundary", false, V::Str),
    prop("Environment", false, V::DictOf(&V::Str, &V::Dict)),
    prop("Events", false, V::DictOf(&V::Str, &V::Dict)),
    prop("Tags", false, V::Dict),
    prop("PropagateTags", false, V::Bool),
    prop("Tracing", false, V::OneOf(&DICT_OR_STR)),
    pass("KmsKeyArn"),
    prop("DeploymentPreference", false, V::Dict),
    pass("ReservedConcurrentExecutions"),
    prop("Layers", false, V::ListOf(&STR_OR_DICT_V)),
    prop("EventInvokeConfig", false, V::Dict),
    pass("EphemeralStorage"),
    prop("AutoPublishAlias", false, V::OneOf(&STR_ONLY)),
    prop("AutoPublishCodeSha256", false, V::OneOf(&STR_ONLY)),
    prop_strict("AutoPublishAliasAllProperties", false, V::Bool),
    pass("VersionDescription"),
    pass("ProvisionedConcurrencyConfig"),
    pass("FileSystemConfigs"),
    pass("ImageConfig"),
    pass("CodeSigningConfigArn"),
    pass("Architectures"),
    prop("SnapStart", false, V::Dict),
    prop("FunctionUrlConfig", false, V::Dict),
    pass("RuntimeManagementConfig"),
    pass("RuntimeConfig"),
    pass("LoggingConfig"),
    pass("RecursiveLoop"),
    pass("SourceKMSKeyArn"),
    prop("CapacityProviderConfig", false, V::Dict),
    pass("AcceleratorConfig"),
    prop("FunctionScalingConfig", false, V::Dict),
    prop(
        "VersionDeletionPolicy",
        false,
        V::StrEnum(&["Delete", "Retain"]),
    ),
    pass("PublishToLatestPublished"),
    pass("TenancyConfig"),
    prop("DurableConfig", false, V::Dict),
];

pub static KIND: ResourceKind = ResourceKind {
    resource_type: "AWS::Serverless::Function",
    properties: PROPS,
    translate,
    referable: &[
        ("Alias", "AWS::Lambda::Alias"),
        ("Version", "AWS::Lambda::Version"),
        ("DestinationTopic", "AWS::SNS::Topic"),
        ("DestinationQueue", "AWS::SQS::Queue"),
    ],
};

fn err<T>(id: &str, msg: impl AsRef<str>) -> TResult<T> {
    Err(Cause::invalid_resource(id, msg.as_ref()).into())
}

/// `self.<name>` cloned.
fn get(f: &Parsed, name: &str) -> Option<Value> {
    f.get(name).cloned()
}

/// `SamResourceMacro._construct_tag_list(tags)`.
pub fn construct_tag_list(id: &str, tags: Option<&Value>) -> TResult<Value> {
    let empty = Map::new();
    let t = tags.and_then(Value::as_object).unwrap_or(&empty);
    for reserved in [
        "lambda:createdBy",
        "serverlessrepo:applicationId",
        "serverlessrepo:semanticVersion",
    ] {
        if t.contains_key(reserved) {
            return err(
                id,
                format!(
                    "{reserved} is a reserved Tag key name and cannot be set on your resource. Please change the tag key in the input."
                ),
            );
        }
    }
    let mut list = vec![json!({"Key": "lambda:createdBy", "Value": "SAM"})];
    list.extend(tag_list(tags.and_then(Value::as_object)));
    Ok(Value::Array(list))
}

/// `SamResourceMacro.validate_before_transform` with the Function's rules (no schema).
fn validate_before_transform(f: &Parsed) -> TResult<()> {
    let present = |p: &str| f.get(p).is_some();
    let mut msgs = Vec::new();
    for pair in [
        ["CapacityProviderConfig", "ProvisionedConcurrencyConfig"],
        ["CapacityProviderConfig", "VpcConfig"],
    ] {
        let p: Vec<String> = pair
            .iter()
            .filter(|x| present(x))
            .map(|x| format!("'{x}'"))
            .collect();
        if p.len() > 1 {
            msgs.push(format!("Cannot specify {} and {} together.", p[0], p[1]));
        }
    }
    for [a, b] in [
        ["FunctionScalingConfig", "CapacityProviderConfig"],
        ["AcceleratorConfig", "CapacityProviderConfig"],
        ["VersionDeletionPolicy", "AutoPublishAlias"],
    ] {
        if present(a) && !present(b) {
            msgs.push(format!("'{a}' requires '{b}'."));
        }
    }
    if msgs.is_empty() {
        Ok(())
    } else {
        err(&f.logical_id, msgs.join("\n"))
    }
}

/// `dead_letter_queue_policy_actions`.
fn dlq_action(t: &str) -> Option<&'static str> {
    match t {
        "SQS" => Some("sqs:SendMessage"),
        "SNS" => Some("sns:Publish"),
        _ => None,
    }
}

fn validate_dlq(f: &Parsed) -> TResult<()> {
    let dlq = f.get("DeadLetterQueue").unwrap();
    let t = dlq.get("Type");
    if !truthy_opt(t) || !truthy_opt(dlq.get("TargetArn")) {
        return err(
            &f.logical_id,
            "'DeadLetterQueue' requires Type and TargetArn properties to be specified.",
        );
    }
    expect(
        t,
        At::Resource(&f.logical_id),
        "DeadLetterQueue.Type",
        Expected::String,
        None,
    )?;
    if dlq_action(t.unwrap().as_str().unwrap()).is_none() {
        return err(
            &f.logical_id,
            "'DeadLetterQueue' requires Type of ['SQS', 'SNS']",
        );
    }
    Ok(())
}

fn validate_tenancy(f: &Parsed) -> TResult<()> {
    if !f.truthy("TenancyConfig") {
        return Ok(());
    }
    let id = &f.logical_id;
    if f.truthy("ProvisionedConcurrencyConfig") {
        return err(id, "Provisioned concurrency is not supported for functions enabled with tenancy configuration.");
    }
    if f.truthy("FunctionUrlConfig") {
        return err(
            id,
            "Function URL is not supported for functions enabled with tenancy configuration.",
        );
    }
    if f.truthy("SnapStart") {
        return err(
            id,
            "SnapStart is not supported for functions enabled with tenancy configuration.",
        );
    }
    if let Some(Value::Object(events)) = f.get("Events").filter(|e| truthy(e)) {
        for e in events.values() {
            let t = e.get("Type");
            if !matches!(t.and_then(Value::as_str), Some("Api" | "HttpApi")) {
                return err(
                    id,
                    format!(
                        "Event source '{}' is not supported for functions enabled with tenancy configuration. Only Api and HttpApi event sources are supported.",
                        t.map(pyrepr::str_).unwrap_or_else(|| "None".into())
                    ),
                );
            }
        }
    }
    Ok(())
}

fn validate_runtime_config(f: &Parsed, ctx: &Ctx<'_>) -> TResult<()> {
    let id = &f.logical_id;
    let rc = f.get("RuntimeConfig");
    let literal_rc = rc.filter(|v| !is_intrinsic(v));
    if literal_rc.is_some() && f.get("PackageType").and_then(Value::as_str) == Some(IMAGE) {
        return err(
            id,
            "RuntimeConfig cannot be used when PackageType is of type `Image`; the image supplies its own runtime.",
        );
    }
    if let Some(rc) = literal_rc {
        let Some(m) = rc.as_object() else {
            return err(
                id,
                "RuntimeConfig must be an object specifying both RuntimeArn and RuntimeAlias.",
            );
        };
        if m.get("RuntimeArn").is_none_or(Value::is_null)
            || m.get("RuntimeAlias").is_none_or(Value::is_null)
        {
            return err(
                id,
                "RuntimeConfig must specify both RuntimeArn and RuntimeAlias.",
            );
        }
    }
    let mut runtime = ctx
        .intrinsics
        .resolved(f.get("Runtime").unwrap_or(&Value::Null))?;
    if is_intrinsic(&runtime) {
        runtime = ctx.mappings.resolve_parameter_refs(&mut runtime)?;
    }
    if runtime.is_null() || is_intrinsic(&runtime) {
        return Ok(());
    }
    let runtime = pyrepr::str_(&runtime);
    if literal_rc.is_some() && runtime != "custom" {
        return err(
            id,
            "Runtime must be 'custom' when RuntimeConfig is specified.",
        );
    }
    if runtime == "custom" && rc.is_none() {
        return err(
            id,
            "'custom' runtime requires a RuntimeConfig to resolve the runtime version.",
        );
    }
    if runtime == "custom" {
        if let Some(Value::Object(ss)) = f.get("SnapStart") {
            let apply_on = ctx
                .intrinsics
                .resolved(ss.get("ApplyOn").unwrap_or(&Value::Null))?;
            if !is_intrinsic(&apply_on) && !apply_on.is_null() && apply_on.as_str() != Some("None")
            {
                return err(id, "SnapStart is not supported for the 'custom' runtime (customer-managed runtimes).");
            }
        }
    }
    Ok(())
}

static SSM_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\{\{resolve:(ssm|ssm-secure|secretsmanager):[a-zA-Z0-9_.\-/]+(:\d+)?\}\}").unwrap()
});

/// `parse_s3_uri` (urlparse + parse_qs).
pub(crate) fn parse_s3_uri(uri: &str) -> Option<(String, String, Option<String>)> {
    let colon = uri.find(':')?;
    let scheme = &uri[..colon];
    if !scheme.eq_ignore_ascii_case("s3") {
        return None;
    }
    let rest = uri[colon + 1..].strip_prefix("//")?;
    let rest = rest.split('#').next().unwrap_or("");
    let (before_q, query) = match rest.find('?') {
        Some(i) => (&rest[..i], &rest[i + 1..]),
        None => (rest, ""),
    };
    let (netloc, path) = match before_q.find('/') {
        Some(i) => (&before_q[..i], &before_q[i..]),
        None => (before_q, ""),
    };
    // urlparse raises ValueError for a bracketed host that is not an IPv6 address.
    if netloc.contains('[') || netloc.contains(']') {
        let host = netloc.rsplit('@').next().unwrap_or(netloc);
        let inner = host.strip_prefix('[').and_then(|h| h.split(']').next());
        if !inner.is_some_and(|h| h.parse::<std::net::Ipv6Addr>().is_ok() || h.starts_with('v')) {
            return None;
        }
    }
    if netloc.is_empty() || path.is_empty() {
        return None;
    }
    let versions: Vec<&str> = query
        .split(['&', ';'])
        .filter_map(|kv| kv.split_once('='))
        .filter(|(k, v)| *k == "versionId" && !v.is_empty())
        .map(|(_, v)| v)
        .collect();
    let version = (versions.len() == 1).then(|| versions[0].to_owned());
    Some((
        netloc.to_owned(),
        path.trim_start_matches('/').to_owned(),
        version,
    ))
}

/// `construct_s3_location_object`.
pub fn s3_location(uri: &Value, id: &str, property: &str) -> TResult<Map<String, Value>> {
    let (bucket, key, version, storage) = match uri {
        Value::Object(m) => {
            if !truthy_opt(m.get("Bucket")) || !truthy_opt(m.get("Key")) {
                return err(
                    id,
                    format!("'{property}' requires Bucket and Key properties to be specified."),
                );
            }
            (
                m["Bucket"].clone(),
                m["Key"].clone(),
                m.get("Version").cloned(),
                m.get("StorageMode").cloned(),
            )
        }
        Value::String(s) => {
            if let Some(m) = SSM_PATTERN.find(s) {
                if m.as_str().contains('/') {
                    return err(
                        id,
                        format!(
                            "Unsupported dynamic reference detected in '{property}'. Please consider using alternative 'FunctionCode' object format."
                        ),
                    );
                }
            }
            let Some((b, k, v)) = parse_s3_uri(s) else {
                return err(
                    id,
                    format!(
                        "'{property}' is not a valid S3 Uri of the form 's3://bucket/key' with optional versionId query parameter."
                    ),
                );
            };
            (Value::from(b), Value::from(k), v.map(Value::from), None)
        }
        _ => return err(id, format!("'{property}' must be of type dict or string.")),
    };
    let mut code = Map::new();
    code.insert("S3Bucket".into(), bucket);
    code.insert("S3Key".into(), key);
    if let Some(v) = version {
        code.insert("S3ObjectVersion".into(), v);
    }
    if let Some(s) = storage {
        code.insert("S3ObjectStorageMode".into(), s);
    }
    Ok(code)
}

/// `_construct_code_dict`.
fn construct_code(f: &Parsed) -> TResult<Value> {
    let id = &f.logical_id;
    let package_type = f
        .get("PackageType")
        .filter(|v| truthy(v))
        .cloned()
        .unwrap_or_else(|| Value::from(ZIP));
    let pt = package_type.as_str();
    if !matches!(pt, Some(ZIP | IMAGE)) {
        return err(
            id,
            format!("invalid 'PackageType' : {}", pyrepr::str_(&package_type)),
        );
    }
    let names: &[&str] = if pt == Some(ZIP) {
        &["InlineCode", "CodeUri"]
    } else {
        &["ImageUri"]
    };
    let present: Vec<&str> = names
        .iter()
        .copied()
        .filter(|n| f.get(n).is_some())
        .collect();
    if present.len() != 1 {
        if pt == Some(ZIP) && present.is_empty() {
            return err(id, "Only one of 'InlineCode' or 'CodeUri' can be set.");
        }
        if pt == Some(IMAGE) {
            return err(id, "'ImageUri' must be set.");
        }
    }
    let mut code = if present.contains(&"InlineCode") {
        Map::from_iter([("ZipFile".to_owned(), get(f, "InlineCode").unwrap())])
    } else if present.contains(&"CodeUri") {
        s3_location(f.get("CodeUri").unwrap(), id, "CodeUri")?
    } else {
        let uri = get(f, "ImageUri").unwrap();
        if !truthy(&uri) {
            return err(
                id,
                "'ImageUri' requires that a image hosted at a registry be specified.",
            );
        }
        Map::from_iter([("ImageUri".to_owned(), uri)])
    };
    if f.truthy("SourceKMSKeyArn") && pt == Some(ZIP) {
        code.insert("SourceKMSKeyArn".into(), get(f, "SourceKMSKeyArn").unwrap());
    }
    Ok(Value::Object(code))
}

/// `_construct_lambda_function`.
fn construct_lambda_function(f: &mut Parsed, ctx: &Ctx<'_>) -> TResult<CfnResource> {
    let id = f.logical_id.clone();
    let mut l = CfnResource::with_attributes(&id, "AWS::Lambda::Function", &f.attributes);
    l.depends_on = f.depends_on.clone();
    if f.truthy("FunctionName") {
        l.set("FunctionName", get(f, "FunctionName"));
    }
    for p in [
        "Handler",
        "Runtime",
        "Description",
        "MemorySize",
        "Timeout",
        "VpcConfig",
        "Role",
        "Environment",
    ] {
        l.set(p, get(f, p));
    }
    l.set("Code", construct_code(f)?);
    for p in ["KmsKeyArn", "ReservedConcurrentExecutions"] {
        l.set(p, get(f, p));
    }
    l.set("Tags", construct_tag_list(&id, f.get("Tags"))?);
    for p in [
        "Layers",
        "FileSystemConfigs",
        "ImageConfig",
        "PackageType",
        "Architectures",
        "SnapStart",
        "EphemeralStorage",
    ] {
        l.set(p, get(f, p));
    }
    if let Some(tracing) = f.get_mut("Tracing") {
        let resolved = ctx.intrinsics.resolve_parameter_refs(tracing)?;
        if truthy(tracing) && resolved.as_str() != Some("Disabled") {
            l.set("TracingConfig", json!({"Mode": tracing.clone()}));
        }
    }
    if f.truthy("DeadLetterQueue") {
        l.set(
            "DeadLetterConfig",
            json!({"TargetArn": f.get("DeadLetterQueue").unwrap()["TargetArn"]}),
        );
    }
    for p in [
        "CodeSigningConfigArn",
        "RuntimeManagementConfig",
        "RuntimeConfig",
        "LoggingConfig",
        "TenancyConfig",
        "RecursiveLoop",
        "DurableConfig",
    ] {
        l.set(p, get(f, p));
    }
    if f.truthy("CapacityProviderConfig") {
        l.set("CapacityProviderConfig", capacity_provider_config(f)?);
    }
    if let Some(ac) = f.get("AcceleratorConfig") {
        if !is_intrinsic(ac) {
            if !ac.is_object() {
                return Err(Cause::property_type(&id, "AcceleratorConfig", Some("map")).into());
            }
            validate_accelerator_config(&id, ac)?;
        }
        l.set("AcceleratorConfig", Some(ac.clone()));
    }
    if f.truthy("FunctionScalingConfig") {
        l.set("FunctionScalingConfig", get(f, "FunctionScalingConfig"));
    }
    if let Some(p) = get(f, "PublishToLatestPublished") {
        l.set("PublishToLatestPublished", p);
    }
    validate_package_type(&l)?;
    Ok(l)
}

/// `_validate_accelerator_config`: the pydantic `AcceleratorConfig` model
/// (`AcceleratorMemorySize: SamIntrinsicable[int]`, extra fields forbidden), with
/// `_format_all_errors` messages.
fn validate_accelerator_config(id: &str, ac: &Value) -> TResult<()> {
    let m = ac.as_object().unwrap();
    let mut msgs = Vec::new();
    match m.get("AcceleratorMemorySize") {
        None => msgs.push("Property 'AcceleratorConfig.AcceleratorMemorySize' is required.".to_owned()),
        Some(v) if !(v.is_object() || pydantic_int(v)) => msgs.push(
            "Property 'AcceleratorConfig.AcceleratorMemorySize' value must be dictionary or integer.".to_owned(),
        ),
        _ => {}
    }
    for k in m.keys().filter(|k| *k != "AcceleratorMemorySize") {
        msgs.push(format!(
            "Property 'AcceleratorConfig.{k}' is an invalid property."
        ));
    }
    if msgs.is_empty() {
        Ok(())
    } else {
        err(id, msgs.join(" "))
    }
}

/// What pydantic v1 accepts for `int` (ints, bools, whole floats, integer strings).
fn pydantic_int(v: &Value) -> bool {
    match v {
        Value::Bool(_) => true,
        Value::Number(n) => {
            n.as_i64().is_some()
                || n.as_u64().is_some()
                || n.as_f64().is_some_and(|f| f.fract() == 0.0)
        }
        Value::String(s) => s.trim().parse::<i64>().is_ok(),
        _ => false,
    }
}

/// `_transform_capacity_provider_config`.
fn capacity_provider_config(f: &Parsed) -> TResult<Value> {
    let c = f.get("CapacityProviderConfig").unwrap();
    // shortcut: upstream validates with pydantic and formats `str(ValidationError)`;
    // only the missing-Arn case is reproduced.
    let Some(arn) = c.get("Arn").filter(|a| !a.is_null()) else {
        return err(&f.logical_id, "Invalid CapacityProviderConfig: 1 validation error for CapacityProviderConfig\nArn\n  field required (type=value_error.missing)");
    };
    let mut ec2 = Map::new();
    ec2.insert("CapacityProviderArn".into(), arn.clone());
    for k in [
        "PerExecutionEnvironmentMaxConcurrency",
        "ExecutionEnvironmentMemoryGiBPerVCpu",
    ] {
        if let Some(v) = c.get(k).filter(|v| !v.is_null()) {
            ec2.insert(k.into(), v.clone());
        }
    }
    Ok(json!({"LambdaManagedInstancesCapacityProviderConfig": ec2}))
}

/// `_validate_package_type`.
fn validate_package_type(l: &CfnResource) -> TResult<()> {
    let id = &l.logical_id;
    let pt = l
        .get("PackageType")
        .filter(|v| truthy(v))
        .and_then(Value::as_str)
        .unwrap_or(ZIP);
    let t = |k: &str| truthy_opt(l.get(k));
    let code = l.get("Code").cloned().unwrap_or(Value::Null);
    match pt {
        ZIP => {
            if !(t("Runtime") && t("Handler")) {
                return err(
                    id,
                    "Runtime and Handler needs to be present when PackageType is of type `Zip`",
                );
            }
            if truthy_opt(code.get("ImageUri")) || t("ImageConfig") {
                return err(
                    id,
                    "ImageUri or ImageConfig cannot be present when PackageType is of type `Zip`",
                );
            }
        }
        IMAGE => {
            if t("Handler") || t("Runtime") || t("Layers") {
                return err(id, "Runtime, Handler, Layers cannot be present when PackageType is of type `Image`");
            }
            if !truthy_opt(code.get("ImageUri")) {
                return err(
                    id,
                    "ImageUri needs to be present when PackageType is of type `Image`",
                );
            }
        }
        _ => return err(id, "PackageType needs to be `Zip` or `Image`"),
    }
    Ok(())
}

/// `_get_resolved_alias_name`.
fn resolved_alias_name(f: &mut Parsed, ctx: &Ctx<'_>) -> TResult<String> {
    let id = f.logical_id.clone();
    let v = f.get_mut("AutoPublishAlias").unwrap();
    match ctx.intrinsics.resolve_parameter_refs(v)? {
        Value::String(s) => Ok(s),
        _ => err(
            &id,
            "'AutoPublishAlias' must be a string or a Ref to a template parameter",
        ),
    }
}

/// `get_logical_id_from_intrinsic`.
fn logical_id_from_intrinsic(v: &Value) -> Option<String> {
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

/// `_construct_version`.
fn construct_version(
    f: &Parsed,
    l: &mut CfnResource,
    ctx: &Ctx<'_>,
    code_sha256: Option<&str>,
) -> TResult<CfnResource> {
    let mut code = l.properties.get("Code").cloned().unwrap_or(Value::Null);
    let resolved_code = ctx.intrinsics.resolve_parameter_refs(&mut code)?;
    l.properties.insert("Code".into(), code);
    let prefix = format!("{}Version", f.logical_id);
    let logical_dict = if f.get("AutoPublishAliasAllProperties") == Some(&Value::Bool(true))
        || f.get("AutoPublishAliasAllProperties").is_some_and(truthy)
    {
        let mut props = l.properties.clone();
        if let Some(Value::Array(layers)) = l.get("Layers").filter(|v| truthy(v)) {
            for layer in layers {
                let Some(layer_id) = logical_id_from_intrinsic(layer) else {
                    continue;
                };
                let Some(layer_res) = ctx.output_resource(&layer_id) else {
                    continue;
                };
                let lp = layer_res
                    .get("Properties")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                if lp.get("PublishLambdaVersion").is_some_and(truthy) {
                    props.insert(layer_id, lp);
                }
            }
        }
        Value::Object(props)
    } else {
        let mut d = match &resolved_code {
            Value::Object(m) => m.clone(),
            _ => Map::new(),
        };
        if let Some(Value::Object(env)) = l.get("Environment").filter(|v| truthy(v)) {
            d.extend(env.clone());
        }
        if let Some(m) = l.get("MemorySize").filter(|v| truthy(v)) {
            d.insert("MemorySize".into(), m.clone());
        }
        if let Some(ss) = l.get("SnapStart").filter(|v| truthy(v)) {
            if ss.get("ApplyOn").and_then(Value::as_str).unwrap_or("None") != "None"
                || ss.get("ApplyOn").is_some_and(|a| !a.is_string())
            {
                d.insert("SnapStart".into(), ss.clone());
            }
        }
        Value::Object(d)
    };
    let version_id = LogicalIdGenerator::new(prefix, Some(&logical_dict), code_sha256).gen();
    let mut attrs = f.passthrough_attributes();
    if !attrs.contains_key("DeletionPolicy") {
        let dp = match f.get("VersionDeletionPolicy") {
            Some(v) => v.clone(),
            None if f.get("CapacityProviderConfig").is_some() => Value::from("Delete"),
            None => Value::from("Retain"),
        };
        attrs.insert("DeletionPolicy".into(), dp);
    }
    let mut v = CfnResource::with_attributes(version_id, "AWS::Lambda::Version", &attrs);
    v.set("FunctionName", l.ref_());
    v.set("Description", get(f, "VersionDescription"));
    if f.get("CapacityProviderConfig").is_some() && f.get("FunctionScalingConfig").is_some() {
        v.set("FunctionScalingConfig", get(f, "FunctionScalingConfig"));
    }
    Ok(v)
}

/// `_construct_alias`.
fn construct_alias(
    f: &Parsed,
    name: &str,
    l: &CfnResource,
    version: &CfnResource,
) -> TResult<CfnResource> {
    if name.is_empty() {
        return err(&f.logical_id, "Alias name is required to create an alias");
    }
    let body = name.strip_suffix('\n').unwrap_or(name);
    let valid = !body.is_empty()
        && body
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && !name.chars().all(|c| c.is_ascii_digit());
    if !valid {
        return err(
            &f.logical_id,
            format!(
                "AutoPublishAlias name ('{name}') must contain only alphanumeric characters, hyphens, or underscores matching (?!^[0-9]+$)([a-zA-Z0-9-_]+) pattern."
            ),
        );
    }
    let alnum = name.replace('-', "D").replace('_', "U");
    let mut a = CfnResource::with_attributes(
        format!("{}Alias{alnum}", l.logical_id),
        "AWS::Lambda::Alias",
        &f.passthrough_attributes(),
    );
    a.set("Name", Value::from(name));
    a.set("FunctionName", l.ref_());
    a.set("FunctionVersion", version.get_att("Version"));
    if f.truthy("ProvisionedConcurrencyConfig") {
        a.set(
            "ProvisionedConcurrencyConfig",
            get(f, "ProvisionedConcurrencyConfig"),
        );
    }
    Ok(a)
}

/// `_construct_function_url` and the two public-access permissions.
fn function_url(
    f: &Parsed,
    l: &CfnResource,
    alias: Option<&CfnResource>,
) -> TResult<Vec<CfnResource>> {
    let cfg = f.get("FunctionUrlConfig").unwrap().clone();
    let id = &l.logical_id;
    let cfg_intrinsic = is_intrinsic(&cfg);
    if !cfg_intrinsic {
        let auth = cfg.get("AuthType");
        if !auth.is_some_and(is_intrinsic)
            && !matches!(
                auth.filter(|a| truthy(a)).and_then(Value::as_str),
                Some("AWS_IAM" | "NONE")
            )
        {
            return err(
                id,
                "AuthType is required to configure function property `FunctionUrlConfig`. Please provide either AWS_IAM or NONE.",
            );
        }
        if let Some(cors) = cfg.get("Cors").filter(|c| truthy(c) && !is_intrinsic(c)) {
            let cors = expect(
                Some(cors),
                At::Resource(id),
                "FunctionUrlConfig.Cors",
                Expected::Map,
                None,
            )?;
            for (k, v) in cors.as_object().unwrap() {
                let (ok, tname) = match k.as_str() {
                    "AllowOrigins" | "AllowMethods" | "AllowHeaders" | "ExposeHeaders" => {
                        (v.is_array(), "list")
                    }
                    "AllowCredentials" => (v.is_boolean(), "bool"),
                    "MaxAge" => (
                        v.is_boolean() || v.as_i64().is_some() || v.as_u64().is_some(),
                        "int",
                    ),
                    _ => {
                        return err(
                            id,
                            format!("{k} is not a valid property for configuring Cors."),
                        )
                    }
                };
                if !is_intrinsic(v) && !ok {
                    return err(id, format!("{k} must be of type {tname}."));
                }
            }
        }
    }
    let target = alias.map(|a| a.ref_()).unwrap_or_else(|| l.ref_());
    let mut url = CfnResource::with_attributes(
        format!("{id}Url"),
        "AWS::Lambda::Url",
        &f.passthrough_attributes(),
    );
    if let Some(c) = cfg.get("Cors").filter(|c| truthy(c)) {
        url.set("Cors", c.clone());
    }
    url.set("AuthType", cfg.get("AuthType").cloned());
    url.set("TargetFunctionArn", target.clone());
    url.set("InvokeMode", cfg.get("InvokeMode").cloned());
    let mut out = vec![url];
    if cfg.get("AuthType").and_then(Value::as_str) == Some("NONE") && !cfg_intrinsic {
        let mut p = CfnResource::with_attributes(
            format!("{id}UrlPublicPermissions"),
            "AWS::Lambda::Permission",
            &f.passthrough_attributes(),
        );
        p.set("Action", Value::from("lambda:InvokeFunctionUrl"));
        p.set("FunctionName", target.clone());
        p.set("Principal", Value::from("*"));
        p.set("FunctionUrlAuthType", Value::from("NONE"));
        let mut q = CfnResource::with_attributes(
            format!("{id}URLInvokeAllowPublicAccess"),
            "AWS::Lambda::Permission",
            &f.passthrough_attributes(),
        );
        q.set("Action", Value::from("lambda:InvokeFunction"));
        q.set("Principal", Value::from("*"));
        q.set("FunctionName", target);
        q.set("InvokedViaFunctionUrl", Value::Bool(true));
        out.push(p);
        out.push(q);
    }
    Ok(out)
}

/// `_resolve_property_to_boolean`.
fn resolve_bool(f: &Parsed, v: &Value, name: &str, ctx: &Ctx<'_>) -> TResult<bool> {
    let mut v = ctx.intrinsics.resolved(v)?;
    let v = ctx.mappings.resolve_parameter_refs(&mut v)?;
    match &v {
        Value::Bool(b) => Ok(*b),
        Value::Number(n) if n.as_f64() == Some(1.0) => Ok(true),
        Value::Number(n) if n.as_f64() == Some(0.0) => Ok(false),
        Value::String(s) if s == "true" || s == "True" => Ok(true),
        Value::String(s) if s == "false" || s == "False" => Ok(false),
        x if is_intrinsic(x) => err(
            &f.logical_id,
            format!(
                "Unsupported intrinsic: the only intrinsic functions supported for property {name} are FindInMap and parameter Refs."
            ),
        ),
        _ => err(&f.logical_id, format!("Invalid value for property {name}.")),
    }
}

/// `_validate_deployment_preference_and_add_update_policy`.
fn deployment_preference(
    f: &mut Parsed,
    alias: Option<&mut CfnResource>,
    ctx: &mut Ctx<'_>,
) -> TResult<()> {
    if !f.truthy("DeploymentPreference") {
        return Ok(());
    }
    let mut dp = f
        .get("DeploymentPreference")
        .unwrap()
        .as_object()
        .cloned()
        .unwrap_or_default();
    for key in ["Enabled", "Type"] {
        if let Some(v) = dp.get(key).cloned() {
            let mut v = ctx.intrinsics.resolved(&v)?;
            let v = ctx.mappings.resolve_parameter_refs(&mut v)?;
            dp.insert(key.into(), v);
        }
    }
    let passthrough = match dp.get("PassthroughCondition").cloned() {
        Some(v) => resolve_bool(f, &v, "PassthroughCondition", ctx)?,
        None => ctx
            .feature_toggle()
            .is_enabled("deployment_preference_condition_fix"),
    };
    dp.insert("PassthroughCondition".into(), Value::Bool(passthrough));
    f.props
        .insert("DeploymentPreference".into(), Value::Object(dp.clone()));
    let condition = f.condition().cloned();
    let propagate = f.truthy("PropagateTags");
    ctx.deployment_preferences.add(
        &f.logical_id,
        &dp,
        condition.as_ref(),
        f.get("Tags"),
        propagate,
    )?;
    if ctx
        .deployment_preferences
        .get(&f.logical_id)
        .is_some_and(|p| p.enabled)
    {
        if !f.truthy("AutoPublishAlias") {
            return err(
                &f.logical_id,
                "'DeploymentPreference' requires AutoPublishAlias property to be specified.",
            );
        }
        if let Some(a) = alias {
            a.set_attribute(
                "UpdatePolicy",
                ctx.deployment_preferences.update_policy(&f.logical_id),
            );
        }
    }
    Ok(())
}

/// `_make_gen_condition_name`.
fn gen_condition_name(name: &str, hash_input: &str) -> String {
    let h = LogicalIdGenerator::new("", Some(&Value::from(hash_input)), None).gen();
    let mut n = format!("{name}{h}");
    if n.len() > CONDITION_CHAR_LIMIT {
        n.truncate(CONDITION_CHAR_LIMIT);
    }
    n
}

/// `_construct_event_invoke_config`.
fn event_invoke_config(
    f: &mut Parsed,
    function_id: &str,
    alias_name: &str,
    alias: Option<&CfnResource>,
    ctx: &mut Ctx<'_>,
) -> TResult<(Vec<CfnResource>, Vec<Value>)> {
    let mut resources = Vec::new();
    let mut policies = Vec::new();
    let resolved = {
        let v = f.get_mut("EventInvokeConfig").unwrap();
        ctx.intrinsics.resolve_parameter_refs(v)?
    };
    let logical_id = format!("{function_id}EventInvokeConfig");
    let mut eic =
        CfnResource::with_attributes(&logical_id, "AWS::Lambda::EventInvokeConfig", &f.attributes);
    if let Some(a) = alias {
        eic.depends_on = Some(json!([a.logical_id]));
    }
    let mut dest_config = Map::new();
    if let Some(input) = resolved.get("DestinationConfig").filter(|v| truthy(v)) {
        expect(
            Some(input),
            At::Resource(&f.logical_id),
            "EventInvokeConfig.DestinationConfig",
            Expected::Map,
            None,
        )?;
        for name in ["OnSuccess", "OnFailure"] {
            let Some(cv) = input.get(name).filter(|v| !v.is_null()) else {
                continue;
            };
            expect(
                Some(cv),
                At::Resource(&f.logical_id),
                &format!("EventInvokeConfig.DestinationConfig.{name}"),
                Expected::Map,
                None,
            )?;
            let (resource, destination, policy) =
                validate_and_inject(f, cv, name, &logical_id, ctx)?;
            dest_config.insert(name.into(), json!({"Destination": destination}));
            resources.extend(resource);
            if let Some(p) = policy {
                policies.push(p);
            }
        }
    }
    eic.set("FunctionName", json!({"Ref": function_id}));
    eic.set(
        "Qualifier",
        Value::from(if alias_name.is_empty() {
            "$LATEST"
        } else {
            alias_name
        }),
    );
    eic.set("DestinationConfig", Value::Object(dest_config));
    eic.set(
        "MaximumEventAgeInSeconds",
        resolved.get("MaximumEventAgeInSeconds").cloned(),
    );
    eic.set(
        "MaximumRetryAttempts",
        resolved.get("MaximumRetryAttempts").cloned(),
    );
    resources.push(eic);
    Ok((resources, policies))
}

/// `_add_event_invoke_managed_policy`.
fn event_invoke_policy(t: Option<&str>, logical_id: &str, arn: &Value) -> Option<Value> {
    Some(match t? {
        "SQS" => docs::sqs_send_message(arn, logical_id),
        "SNS" => docs::sns_publish(arn, logical_id),
        "EventBridge" => docs::event_bus_put_events(arn, logical_id),
        "Lambda" => docs::lambda_invoke_function(arn, logical_id),
        "S3Bucket" => docs::s3_send_event_payload(arn, logical_id),
        _ => return None,
    })
}

/// `_validate_and_inject_resource`.
fn validate_and_inject(
    f: &Parsed,
    dest: &Value,
    event: &str,
    logical_id: &str,
    ctx: &mut Ctx<'_>,
) -> TResult<(Option<CfnResource>, Value, Option<Value>)> {
    let accepted = ["SQS", "SNS", "EventBridge", "Lambda", "S3Bucket"];
    let resource_logical_id = format!("{logical_id}{event}");
    let ty = dest.get("Type").and_then(Value::as_str);
    if !ty.is_some_and(|t| accepted.contains(&t)) {
        return err(
            &f.logical_id,
            format!(
                "'Type: {}' must be one of {}",
                dest.get("Type")
                    .map(pyrepr::str_)
                    .unwrap_or_else(|| "None".into()),
                pyrepr::repr_list(&accepted)
            ),
        );
    }
    let destination = dest.get("Destination").filter(|d| !d.is_null());
    let mut out_destination = destination.cloned().unwrap_or(Value::Null);
    let mut resource = None;
    let mut policy = None;
    let (property_condition, dest_arn) = get_or_make_condition(destination, logical_id, ctx)?;
    if destination.is_none() || property_condition.is_some() {
        let combined = make_and_conditions(
            f.condition().map(pyrepr::str_),
            property_condition.clone(),
            &f.logical_id,
            ctx,
        );
        if matches!(ty, Some("SQS" | "SNS")) {
            let mut r = if ty == Some("SQS") {
                CfnResource::with_attributes(
                    format!("{resource_logical_id}Queue"),
                    "AWS::SQS::Queue",
                    &f.passthrough_attributes(),
                )
            } else {
                CfnResource::with_attributes(
                    format!("{resource_logical_id}Topic"),
                    "AWS::SNS::Topic",
                    &f.passthrough_attributes(),
                )
            };
            if let Some(c) = &combined {
                r.set_attribute("Condition", Value::from(c.clone()));
            }
            let arn = if ty == Some("SQS") {
                r.get_att("Arn")
            } else {
                r.ref_()
            };
            out_destination = match &property_condition {
                Some(pc) => json!({"Fn::If": [pc, arn, dest_arn.clone().unwrap_or(Value::Null)]}),
                None => arn,
            };
            policy = event_invoke_policy(ty, &resource_logical_id, &out_destination);
            resource = Some(r);
        } else {
            return err(
                &f.logical_id,
                "Destination is required if Type is not ['SQS', 'SNS']",
            );
        }
    }
    if let (Some(d), None) = (destination, &property_condition) {
        policy = event_invoke_policy(ty, &resource_logical_id, d);
    }
    Ok((resource, out_destination, policy))
}

/// `_get_or_make_condition`.
fn get_or_make_condition(
    destination: Option<&Value>,
    logical_id: &str,
    ctx: &mut Ctx<'_>,
) -> TResult<(Option<String>, Option<Value>)> {
    let Some(d) = destination else {
        return Ok((None, None));
    };
    if !is_intrinsic_if(d) {
        return Ok((None, None));
    }
    let Some(items) = d["Fn::If"].as_array().filter(|a| a.len() == 3) else {
        return err(
            logical_id,
            "Malformed 'Destination' property: Fn::If requires 3 arguments.",
        );
    };
    let (a, b) = (
        is_intrinsic_no_value(&items[1]),
        is_intrinsic_no_value(&items[2]),
    );
    if a && b {
        return Ok((None, None));
    }
    let cond = pyrepr::str_(&items[0]);
    if a {
        return Ok((Some(cond), Some(items[2].clone())));
    }
    if b {
        let not = gen_condition_name(&format!("NOT{cond}"), logical_id);
        ctx.conditions_mut()
            .insert(not.clone(), json!({"Fn::Not": [{"Condition": cond}]}));
        return Ok((Some(not), Some(items[1].clone())));
    }
    Ok((None, None))
}

/// `_make_and_conditions`.
fn make_and_conditions(
    resource: Option<String>,
    property: Option<String>,
    logical_id: &str,
    ctx: &mut Ctx<'_>,
) -> Option<String> {
    match (resource, property) {
        (None, p) => p,
        (r, None) => r,
        (Some(r), Some(p)) => {
            let name = gen_condition_name(&format!("{r}AND{p}"), logical_id);
            ctx.conditions_mut().insert(
                name.clone(),
                // Upstream hands pre-wrapped `{"Condition": ..}` items to
                // `make_and_condition`, which wraps each again.
                json!({"Fn::And": [{"Condition": {"Condition": r}}, {"Condition": {"Condition": p}}]}),
            );
            Some(name)
        }
    }
}

/// `_construct_role`.
fn construct_role(
    f: &mut Parsed,
    event_invoke_policies: Vec<Value>,
    ctx: &mut Ctx<'_>,
) -> TResult<CfnResource> {
    let partition = ctx.partition;
    let arn = |n: &str| Value::from(format!("arn:{partition}:iam::aws:policy/{n}"));
    let mut managed = vec![if f.truthy("DurableConfig") {
        arn("service-role/AWSLambdaBasicDurableExecutionRolePolicy")
    } else {
        arn("service-role/AWSLambdaBasicExecutionRole")
    }];
    if let Some(t) = f.get_mut("Tracing") {
        let resolved = ctx.intrinsics.resolve_parameter_refs(t)?;
        if truthy(t) && resolved.as_str() != Some("Disabled") {
            managed.push(arn(if partition == "aws" {
                "AWSXrayWriteOnlyAccess"
            } else {
                "AWSXRayDaemonWriteAccess"
            }));
        }
    }
    if f.truthy("VpcConfig") {
        managed.push(arn("service-role/AWSLambdaVPCAccessExecutionRole"));
    }
    let mut docs_list = Vec::new();
    if f.truthy("DeadLetterQueue") {
        let dlq = f.get("DeadLetterQueue").unwrap();
        let action = dlq["Type"]
            .as_str()
            .and_then(dlq_action)
            .unwrap_or_default();
        docs_list.push(docs::dead_letter_queue_policy(action, &dlq["TargetArn"]));
    }
    if f.truthy("EventInvokeConfig") {
        docs_list.extend(event_invoke_policies);
    }
    let policies = ResourcePolicies::new(f.get("Policies"), false)?;
    let tags = construct_tag_list(&f.logical_id, f.get("Tags"))?;
    policies::construct_role(
        RoleSpec {
            resource_logical_id: &f.logical_id,
            attributes: f.passthrough_attributes(),
            assume_role_policy_document: get(f, "AssumeRolePolicyDocument")
                .unwrap_or_else(docs::lambda_assume_role_policy),
            policies,
            managed_policy_arns: managed,
            policy_documents: docs_list,
            role_path: get(f, "RolePath"),
            permissions_boundary: get(f, "PermissionsBoundary"),
            tags: Some(tags),
        },
        ctx,
    )
}

/// `_event_resources_to_link`.
fn link_events(f: &Parsed, ctx: &Ctx<'_>) -> TResult<Vec<(String, Map<String, Value>)>> {
    let mut out = Vec::new();
    let Some(Value::Object(events)) = f.get("Events").filter(|e| truthy(e)) else {
        return Ok(out);
    };
    for (event_id, event) in events {
        let (kind, parsed) = eventsources::from_dict(&f.logical_id, event_id, event)?;
        let linked = match kind.link {
            Some(link) => link(&parsed, ctx)?,
            None => Map::new(),
        };
        out.push((event_id.clone(), linked));
    }
    Ok(out)
}

/// `order_events` sort key.
fn event_order_key(id: &str, e: &Value) -> String {
    match e.get("Properties").and_then(|p| p.get("Path")) {
        Some(Value::String(p)) => p.clone(),
        _ => id.to_owned(),
    }
}

fn translate(f: &mut Parsed, ctx: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    let fid = f.logical_id.clone();
    let linked = link_events(f, ctx).map_err(|e| event_to_resource(e, &fid))?;

    validate_before_transform(f)?;
    if f.truthy("DeadLetterQueue") {
        validate_dlq(f)?;
    }
    validate_tenancy(f)?;
    validate_runtime_config(f, ctx)?;

    let mut lambda = construct_lambda_function(f, ctx)?;
    if f.truthy("ProvisionedConcurrencyConfig") && !f.truthy("AutoPublishAlias") {
        return err(
            &fid,
            "To set ProvisionedConcurrencyConfig AutoPublishALias must be defined on the function",
        );
    }

    let mut alias: Option<CfnResource> = None;
    let mut version: Option<CfnResource> = None;
    let mut alias_name = String::new();
    if f.truthy("AutoPublishAlias") {
        alias_name = resolved_alias_name(f, ctx)?;
        let mut code_sha256 = None;
        if f.truthy("AutoPublishCodeSha256") {
            let sha = ctx
                .intrinsics
                .resolve_parameter_refs(f.get_mut("AutoPublishCodeSha256").unwrap())?;
            let Value::String(sha) = sha else {
                return err(&fid, "AutoPublishCodeSha256 must be a string");
            };
            let description = match f.get_mut("Description") {
                Some(d) => ctx.intrinsics.resolve_parameter_refs(d)?,
                None => Value::Null,
            };
            let new = if !truthy(&description) || description.is_string() {
                if truthy(&description) {
                    Value::from(format!("{} {sha}", description.as_str().unwrap()))
                } else {
                    Value::from(sha.clone())
                }
            } else {
                json!({"Fn::Join": [" ", [description, sha]]})
            };
            lambda.set("Description", new);
            code_sha256 = Some(sha);
        }
        let v = construct_version(f, &mut lambda, ctx, code_sha256.as_deref())?;
        alias = Some(construct_alias(f, &alias_name, &lambda, &v)?);
        version = Some(v);
    }

    let mut resources = vec![];
    let mut url_resources = vec![];
    if f.truthy("FunctionUrlConfig") {
        url_resources = function_url(f, &lambda, alias.as_ref())?;
    }

    deployment_preference(f, alias.as_mut(), ctx)?;

    let mut eic_resources = vec![];
    let mut eic_policies = vec![];
    if f.truthy("EventInvokeConfig") {
        let (r, p) = event_invoke_config(f, &fid, &alias_name, alias.as_ref(), ctx)?;
        eic_resources = r;
        eic_policies = p;
    }

    let mut role = construct_role(f, eic_policies, ctx)?;
    let mut role_in_output = false;
    match lambda.properties.get_mut("Role") {
        None => {
            lambda.set("Role", role.get_att("Arn"));
            role_in_output = true;
        }
        Some(r) if is_intrinsic_if(r) => {
            let resolved = ctx.intrinsics.resolve_parameter_refs(r)?;
            let Some(items) = resolved
                .get("Fn::If")
                .and_then(Value::as_array)
                .filter(|a| a.len() == 3)
            else {
                return err(
                    &fid,
                    "Malformed 'Role' property: Fn::If requires 3 arguments.",
                );
            };
            let (cond, if_v, else_v) = (items[0].clone(), items[1].clone(), items[2].clone());
            let arn = role.get_att("Arn");
            let cond_s = pyrepr::str_(&cond);
            let new_role = match (is_intrinsic_no_value(&if_v), is_intrinsic_no_value(&else_v)) {
                (true, true) => Some(arn),
                (true, false) => {
                    role.set_attribute("Condition", cond.clone());
                    Some(json!({"Fn::If": [cond, arn, else_v]}))
                }
                (false, true) => {
                    role.set_attribute("Condition", Value::from(format!("NOT{cond_s}")));
                    ctx.conditions_mut().insert(
                        format!("NOT{cond_s}"),
                        json!({"Fn::Not": [{"Condition": cond}]}),
                    );
                    Some(json!({"Fn::If": [cond, if_v, arn]}))
                }
                (false, false) => None,
            };
            if let Some(nr) = new_role {
                lambda.set("Role", nr);
                role_in_output = true;
            }
        }
        Some(_) => {}
    }

    // Events connect to the alias when there is one.
    let target = match &alias {
        Some(a) => FunctionTarget {
            logical_id: a.logical_id.clone(),
            name: None,
            arn: a.ref_(),
            attributes: a.attributes.clone(),
        },
        None => FunctionTarget {
            logical_id: lambda.logical_id.clone(),
            name: Some(lambda.ref_()),
            arn: lambda.get_att("Arn"),
            attributes: lambda.attributes.clone(),
        },
    };
    let event_resources = generate_event_resources(f, &target, &mut role, linked, ctx)
        .map_err(|e| event_to_resource(e, &fid))?;

    resources.push(lambda);
    if let (Some(v), Some(a)) = (version, alias) {
        resources.push(v);
        resources.push(a);
    }
    resources.extend(url_resources);
    resources.extend(eic_resources);
    if role_in_output {
        resources.push(role);
    }
    resources.extend(event_resources);
    propagate_tags(&mut resources, f.get("Tags"), f.get("PropagateTags"));
    Ok(resources)
}

/// `except InvalidEventException as e: raise InvalidResourceException(self.logical_id, e.message)`.
fn event_to_resource(e: Error, fid: &str) -> Error {
    match e {
        Error::Cause(c) if c.is_event() => Error::Cause(c.into_resource(fid)),
        other => other,
    }
}

/// `_generate_event_resources`.
fn generate_event_resources(
    f: &Parsed,
    target: &FunctionTarget,
    role: &mut CfnResource,
    linked: Vec<(String, Map<String, Value>)>,
    ctx: &mut Ctx<'_>,
) -> TResult<Vec<CfnResource>> {
    let mut out = Vec::new();
    let Some(Value::Object(events)) = f.get("Events").filter(|e| truthy(e)) else {
        return Ok(out);
    };
    let mut ordered: Vec<(&String, &Value)> = events.iter().collect();
    ordered.sort_by_key(|(id, e)| event_order_key(id, e));
    for (event_id, event) in ordered {
        let (kind, mut parsed) = eventsources::from_dict(&f.logical_id, event_id, event)?;
        let linked = linked
            .iter()
            .find(|(id, _)| id == event_id)
            .map(|(_, l)| l.clone())
            .unwrap_or_default();
        let mut ectx = EventCtx {
            function: target,
            role,
            linked,
        };
        out.extend((kind.translate)(&mut parsed, &mut ectx, ctx)?);
    }
    Ok(out)
}
