//! `AWS::Serverless::NetworkConnector` (upstream `SamNetworkConnector`,
//! `model/network_connector/generators.py`,
//! `internal/schema_source/aws_serverless_networkconnector.py`).

use sam_template::intrinsics::is_intrinsic;
use serde_json::{json, Value};

use crate::error::{Cause, TResult};
use crate::model::{prop_strict, CfnResource, Parsed, PropSpec, V};
use crate::policies::{self, docs, ResourcePolicies, RoleSpec};
use crate::pyrepr;
use crate::resources::gen_common::{main_resource, propagate_tags_combine, sam_tags};
use crate::resources::schema::{self, opt, req, Field, Ty, DICT_OR_STR, LIST_OF_DICT_OR_STR};
use crate::resources::ResourceKind;
use crate::translator::Ctx;
use crate::util::truthy;

static STR_OR_DICT: [V; 2] = [V::Str, V::Dict];

const PROPS: &[PropSpec] = &[
    prop_strict("Name", false, V::OneOf(&STR_OR_DICT)),
    prop_strict("VpcConfig", true, V::Dict),
    prop_strict("ComputeTypes", false, V::List),
    prop_strict("OperatorRole", false, V::OneOf(&STR_OR_DICT)),
    prop_strict("Tags", false, V::Dict),
    prop_strict("PropagateTags", false, V::Bool),
];

pub static KIND: ResourceKind = ResourceKind {
    resource_type: "AWS::Serverless::NetworkConnector",
    validate_setattr: true,
    properties: PROPS,
    translate,
    referable: &[],
};

const VALID_COMPUTE_TYPES: &[&str] = &["MicroVm", "WebFunction"];
const VALID_NETWORK_PROTOCOLS: &[&str] = &["IPv4", "DualStack"];
const VALID_ELASTIC_IP_TYPES: &[&str] = &["None", "ServiceManaged"];

// --- schema (aws_serverless_networkconnector.Properties) -------------------------------
static ELASTIC_IP_CONFIGURATION: &[Field] = &[req(
    "Type",
    Ty::Union(&[Ty::Dict, Ty::Lit(VALID_ELASTIC_IP_TYPES)]),
)];
static VPC_CONFIG: &[Field] = &[
    req("SubnetIds", LIST_OF_DICT_OR_STR),
    req("SecurityGroupIds", LIST_OF_DICT_OR_STR),
    req(
        "NetworkProtocol",
        Ty::Union(&[Ty::Dict, Ty::Lit(VALID_NETWORK_PROTOCOLS)]),
    ),
    opt(
        "ElasticIpConfiguration",
        Ty::Model(ELASTIC_IP_CONFIGURATION),
    ),
];
// shortcut: ComputeTypes' `min_items=1, max_items=1` is not checked here; the
// `_validate_compute_types` check that runs first rejects every such list.
static SCHEMA: &[Field] = &[
    opt("Name", DICT_OR_STR),
    req("VpcConfig", Ty::Model(VPC_CONFIG)),
    opt(
        "ComputeTypes",
        Ty::List(&Ty::Union(&[Ty::Dict, Ty::Lit(VALID_COMPUTE_TYPES)])),
    ),
    opt("OperatorRole", DICT_OR_STR),
    opt("Tags", Ty::Dict),
    opt("PropagateTags", Ty::Bool),
];

fn err<T>(id: &str, msg: String) -> TResult<T> {
    Err(Cause::invalid_resource(id, &msg).into())
}

fn one_of(id: &str, what: &str, valid: &[&str], got: &Value) -> TResult<()> {
    if got.as_str().is_some_and(|s| valid.contains(&s)) {
        return Ok(());
    }
    err(
        id,
        format!(
            "'{what}' must be one of {}, got {}.",
            pyrepr::repr_list(valid),
            pyrepr::repr(got)
        ),
    )
}

/// `_validate_compute_types`, `_validate_network_protocol`, `_validate_elastic_ip_type`.
fn validate(f: &Parsed) -> TResult<()> {
    let id = &f.logical_id;
    if let Some(Value::Array(types)) = f.get("ComputeTypes") {
        if types.len() != 1 {
            return err(
                id,
                format!(
                    "'ComputeTypes' must contain exactly one value, got {}.",
                    types.len()
                ),
            );
        }
        for t in types {
            if is_intrinsic(t) {
                continue;
            }
            if !t.as_str().is_some_and(|s| VALID_COMPUTE_TYPES.contains(&s)) {
                return err(
                    id,
                    format!(
                        "'ComputeTypes' values must be one of {}, got {}.",
                        pyrepr::repr_list(VALID_COMPUTE_TYPES),
                        pyrepr::repr(t)
                    ),
                );
            }
        }
    }
    let vpc = f.get("VpcConfig");
    if let Some(p) = vpc
        .and_then(|v| v.get("NetworkProtocol"))
        .filter(|p| !p.is_null() && !is_intrinsic(p))
    {
        one_of(id, "VpcConfig.NetworkProtocol", VALID_NETWORK_PROTOCOLS, p)?;
    }
    if let Some(eip) = vpc
        .and_then(|v| v.get("ElasticIpConfiguration"))
        .filter(|e| e.is_object() && !is_intrinsic(e))
    {
        if let Some(t) = eip.get("Type").filter(|t| !t.is_null() && !is_intrinsic(t)) {
            one_of(
                id,
                "VpcConfig.ElasticIpConfiguration.Type",
                VALID_ELASTIC_IP_TYPES,
                t,
            )?;
        }
    }
    Ok(())
}

/// `_may_use_elastic_ip`.
fn may_use_elastic_ip(vpc: &Value) -> bool {
    match vpc.get("ElasticIpConfiguration").filter(|e| !e.is_null()) {
        None => false,
        Some(e) if !e.is_object() || is_intrinsic(e) => true,
        Some(e) => e.get("Type").and_then(Value::as_str) != Some("None"),
    }
}

fn elastic_ip_policy() -> Value {
    json!({
        "PolicyName": "NetworkConnectorElasticIpPolicy",
        "PolicyDocument": {
            "Version": "2012-10-17",
            "Statement": [
                {"Effect": "Allow", "Action": "ec2:AllocateAddress",
                 "Resource": {"Fn::Sub": "arn:${AWS::Partition}:ec2:*:*:elastic-ip/*"}},
                {"Effect": "Allow", "Action": "ec2:AssociateAddress",
                 "Resource": {"Fn::Sub": "arn:${AWS::Partition}:ec2:*:*:elastic-ip/*"},
                 "Condition": {"StringLike": {"aws:ResourceTag/aws:lambda:networkConnectorId": "nc-*"}}},
                {"Effect": "Allow", "Action": ["ec2:AllocateAddress", "ec2:AssociateAddress"],
                 "Resource": {"Fn::Sub": "arn:${AWS::Partition}:ec2:*:*:network-interface/*"},
                 "Condition": {"StringEquals": {"ec2:ManagedResourceOperator": "network-connectors.lambda.amazonaws.com"}}},
            ],
        },
    })
}

fn translate(f: &mut Parsed, ctx: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    validate(f)?;
    schema::validate_properties(&f.logical_id, &f.props, SCHEMA)?;
    let vpc = f.get("VpcConfig").cloned().unwrap_or(Value::Null);
    let mut resources = Vec::new();

    let mut operator_role = f.get("OperatorRole").cloned();
    if !operator_role.as_ref().is_some_and(truthy) {
        let arn = Value::from(format!(
            "arn:{}:iam::aws:policy/AWSLambdaNetworkConnectorOperatorPolicy",
            ctx.partition
        ));
        let policy_documents = if may_use_elastic_ip(&vpc) {
            vec![elastic_ip_policy()]
        } else {
            vec![]
        };
        let mut role = policies::construct_role(
            RoleSpec {
                resource_logical_id: &f.logical_id,
                attributes: f.passthrough_attributes(),
                assume_role_policy_document: docs::assume_role_for("lambda.amazonaws.com"),
                policies: ResourcePolicies::new(None, false)?,
                managed_policy_arns: vec![arn],
                policy_documents,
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

    let mut connector = main_resource(
        &f.logical_id,
        "AWS::Lambda::NetworkConnector",
        f.depends_on.as_ref(),
        &f.attributes,
    );
    if let Some(n) = f.get("Name").filter(|v| truthy(v)) {
        connector.set("Name", n.clone());
    }
    let compute_types = f
        .get("ComputeTypes")
        .filter(|v| truthy(v))
        .cloned()
        .unwrap_or_else(|| json!(["MicroVm"]));
    let mut egress = vpc.as_object().cloned().unwrap_or_default();
    egress.insert("AssociatedComputeResourceTypes".into(), compute_types);
    connector.set(
        "Configuration",
        json!({"VpcEgressConfiguration": Value::Object(egress)}),
    );
    connector.set("OperatorRole", operator_role);
    connector.set("Tags", sam_tags(f.get("Tags")));
    resources.push(connector);

    propagate_tags_combine(&mut resources, f.get("Tags"), f.get("PropagateTags"));
    Ok(resources)
}
