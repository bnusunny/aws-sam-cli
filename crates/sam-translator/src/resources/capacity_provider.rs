//! `AWS::Serverless::CapacityProvider` (upstream `SamCapacityProvider`,
//! `model/capacity_provider/generators.py`,
//! `internal/schema_source/aws_serverless_capacity_provider.py`).

use serde_json::{json, Map, Value};

use crate::error::{Cause, TResult};
use crate::model::{prop_strict, tag_list, CfnResource, Parsed, PropSpec, V};
use crate::policies::{self, docs, ResourcePolicies, RoleSpec};
use crate::resources::gen_common::{main_resource, propagate_tags_combine, sam_tags};
use crate::resources::schema::{
    self, opt, req, Field, Ty, DICT_OR_FLOAT, DICT_OR_INT, DICT_OR_LIST_OF_DICT_OR_STR,
};
use crate::resources::ResourceKind;
use crate::translator::Ctx;
use crate::util::truthy;

static STR_OR_DICT: [V; 2] = [V::Str, V::Dict];

const PROPS: &[PropSpec] = &[
    prop_strict("CapacityProviderName", false, V::OneOf(&STR_OR_DICT)),
    prop_strict("VpcConfig", true, V::Dict),
    prop_strict("OperatorRole", false, V::OneOf(&STR_OR_DICT)),
    prop_strict("Tags", false, V::Dict),
    prop_strict("PropagateTags", false, V::Bool),
    prop_strict("InstanceRequirements", false, V::Dict),
    prop_strict("ScalingConfig", false, V::Dict),
    prop_strict("KmsKeyArn", false, V::OneOf(&STR_OR_DICT)),
    prop_strict("LoggingConfig", false, V::Dict),
    prop_strict("ManagedResourceTags", false, V::Dict),
];

pub static KIND: ResourceKind = ResourceKind {
    resource_type: "AWS::Serverless::CapacityProvider",
    validate_setattr: true,
    properties: PROPS,
    translate,
    referable: &[],
};

// --- schema (aws_serverless_capacity_provider.Properties) ------------------------------
static MANAGED_RESOURCE_TAGS: &[Field] = &[opt("Tags", Ty::Dict)];
static VPC_CONFIG: &[Field] = &[
    opt("SecurityGroupIds", DICT_OR_LIST_OF_DICT_OR_STR),
    req("SubnetIds", DICT_OR_LIST_OF_DICT_OR_STR),
];
static INSTANCE_REQUIREMENTS: &[Field] = &[
    opt("Architectures", DICT_OR_LIST_OF_DICT_OR_STR),
    opt("AllowedTypes", DICT_OR_LIST_OF_DICT_OR_STR),
    opt("ExcludedTypes", DICT_OR_LIST_OF_DICT_OR_STR),
];
static SCALING_CONFIG: &[Field] = &[
    opt("MaxVCpuCount", DICT_OR_INT),
    opt("AverageCPUUtilization", DICT_OR_FLOAT),
    opt("AverageGPUUtilization", DICT_OR_FLOAT),
];
static SCHEMA: &[Field] = &[
    opt("CapacityProviderName", Ty::Any),
    req("VpcConfig", Ty::Model(VPC_CONFIG)),
    opt("OperatorRole", Ty::Any),
    opt("Tags", Ty::Dict),
    opt("PropagateTags", Ty::Bool),
    opt("InstanceRequirements", Ty::Model(INSTANCE_REQUIREMENTS)),
    opt("ScalingConfig", Ty::Model(SCALING_CONFIG)),
    opt("LoggingConfig", Ty::Any),
    opt("ManagedResourceTags", Ty::Model(MANAGED_RESOURCE_TAGS)),
    opt("KmsKeyArn", Ty::Any),
];

/// `validate_before_transform`: the model, then `__validation_rules__`.
fn validate_before_transform(f: &Parsed) -> TResult<Map<String, Value>> {
    let model = schema::validate_properties(&f.logical_id, &f.props, SCHEMA)?;
    let ir = model.get("InstanceRequirements").unwrap_or(&Value::Null);
    let present: Vec<String> = ["AllowedTypes", "ExcludedTypes"]
        .iter()
        .filter(|k| ir.get(**k).is_some_and(|v| !v.is_null()))
        .map(|k| format!("'InstanceRequirements.{k}'"))
        .collect();
    if present.len() > 1 {
        return Err(Cause::invalid_resource(
            &f.logical_id,
            &format!("Cannot specify {} and {} together.", present[0], present[1]),
        )
        .into());
    }
    Ok(model)
}

/// `model.X.dict(exclude_none=True) if model.X else None`, then the generator's `or {}`.
fn sub_dict(model: &Map<String, Value>, name: &str) -> Map<String, Value> {
    match model.get(name).map(schema::exclude_none) {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

fn nonnull<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a Value> {
    m.get(k).filter(|v| !v.is_null())
}

fn translate(f: &mut Parsed, ctx: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    let model = validate_before_transform(f)?;
    let passthrough = f.passthrough_attributes();
    let mut resources = Vec::new();

    let mut operator_role = nonnull(&model, "OperatorRole").cloned();
    if !operator_role.as_ref().is_some_and(truthy) {
        let arn = Value::from(format!(
            "arn:{}:iam::aws:policy/AWSLambdaManagedEC2ResourceOperator",
            ctx.partition
        ));
        let mut role = policies::construct_role(
            RoleSpec {
                resource_logical_id: &f.logical_id,
                attributes: passthrough.clone(),
                assume_role_policy_document: docs::lambda_assume_role_policy(),
                policies: ResourcePolicies::new(None, false)?,
                managed_policy_arns: vec![arn],
                policy_documents: vec![],
                role_path: None,
                permissions_boundary: None,
                tags: Some(sam_tags(None)),
            },
            ctx,
        )?;
        role.logical_id = format!("{}OperatorRole", f.logical_id);
        operator_role = Some(role.get_att("Arn"));
        resources.push(role);
    }

    let mut cp = main_resource(
        &f.logical_id,
        "AWS::Lambda::CapacityProvider",
        f.depends_on.as_ref(),
        &f.attributes,
    );
    if let Some(n) = nonnull(&model, "CapacityProviderName").filter(|v| truthy(v)) {
        cp.set("CapacityProviderName", n.clone());
    }
    // `model.VpcConfig.dict()` (None fields kept), cleaned up by the generator.
    if let Some(Value::Object(vpc)) = model.get("VpcConfig") {
        let mut out = Map::new();
        out.insert("SubnetIds".into(), vpc["SubnetIds"].clone());
        if let Some(sg) = nonnull(vpc, "SecurityGroupIds") {
            out.insert("SecurityGroupIds".into(), sg.clone());
        }
        cp.set("VpcConfig", Value::Object(out));
    }
    if let Some(r) = operator_role.filter(truthy) {
        cp.set(
            "PermissionsConfig",
            json!({"CapacityProviderOperatorRoleArn": r}),
        );
    }
    cp.set("Tags", sam_tags(nonnull(&model, "Tags")));

    let ir = sub_dict(&model, "InstanceRequirements");
    if !ir.is_empty() {
        let mut out = Map::new();
        for (from, to) in [
            ("Architectures", "Architectures"),
            ("AllowedTypes", "AllowedInstanceTypes"),
            ("ExcludedTypes", "ExcludedInstanceTypes"),
        ] {
            if let Some(v) = nonnull(&ir, from) {
                out.insert(to.into(), v.clone());
            }
        }
        cp.set("InstanceRequirements", Value::Object(out));
    }

    let sc = sub_dict(&model, "ScalingConfig");
    if !sc.is_empty() {
        let mut out = Map::new();
        if let Some(v) = nonnull(&sc, "MaxVCpuCount") {
            out.insert("MaxVCpuCount".into(), v.clone());
        }
        let mut policies = Vec::new();
        for (k, metric) in [
            (
                "AverageCPUUtilization",
                "LambdaCapacityProviderAverageCPUUtilization",
            ),
            (
                "AverageGPUUtilization",
                "LambdaCapacityProviderAverageGPUUtilization",
            ),
        ] {
            if let Some(v) = nonnull(&sc, k) {
                policies.push(json!({"PredefinedMetricType": metric, "TargetValue": v}));
            }
        }
        if policies.is_empty() {
            out.insert("ScalingMode".into(), json!("Auto"));
        } else {
            out.insert("ScalingMode".into(), json!("Manual"));
            out.insert("ScalingPolicies".into(), Value::Array(policies));
        }
        cp.set("CapacityProviderScalingConfig", Value::Object(out));
    }

    if let Some(k) = nonnull(&model, "KmsKeyArn").filter(|v| truthy(v)) {
        cp.set("KmsKeyArn", k.clone());
    }
    if let Some(l) = nonnull(&model, "LoggingConfig").filter(|v| truthy(v)) {
        cp.set("TelemetryConfig", json!({"LoggingConfig": l}));
    }
    let mrt = sub_dict(&model, "ManagedResourceTags");
    if !mrt.is_empty() {
        let v = match mrt.get("Tags") {
            Some(t) => json!({"Mode": "Explicit", "ExplicitTags": tag_list(t.as_object())}),
            None => json!({}),
        };
        cp.set("PropagateTags", v);
    }
    resources.push(cp);

    propagate_tags_combine(
        &mut resources,
        nonnull(&model, "Tags"),
        f.get("PropagateTags"),
    );
    Ok(resources)
}
