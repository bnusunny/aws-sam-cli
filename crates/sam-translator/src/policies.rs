//! `Policies` property handling and execution-role construction (upstream
//! `model/resource_policies.py`, `model/role_utils/role_constructor.py`,
//! `internal/managed_policies.py`, `model/iam.py::IAMRolePolicies`).

use std::collections::BTreeMap;
use std::sync::LazyLock;

use sam_template::intrinsics::{is_intrinsic, is_intrinsic_if, is_intrinsic_no_value};
use serde_json::{json, Map, Value};

use crate::error::{Cause, TResult};
use crate::model::CfnResource;
use crate::translator::Ctx;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyKind {
    Managed,
    Statement,
    Template,
    Unknown,
}

/// `ResourcePolicies`: the entries of a `Policies` property with their types.
pub struct ResourcePolicies {
    pub entries: Vec<(Value, PolicyKind)>,
}

impl ResourcePolicies {
    /// `with_templates` is "a policy template processor was given".
    pub fn new(policies: Option<&Value>, with_templates: bool) -> TResult<Self> {
        let Some(p) = policies.filter(|p| crate::util::truthy(p)) else {
            return Ok(ResourcePolicies { entries: vec![] });
        };
        let list = match p {
            Value::Array(a) => a.clone(),
            other => vec![other.clone()],
        };
        let mut entries = Vec::new();
        for item in list {
            let k = kind(&item, with_templates)?;
            entries.push((item, k));
        }
        Ok(ResourcePolicies { entries })
    }
}

fn kind(policy: &Value, with_templates: bool) -> TResult<PolicyKind> {
    if policy.is_string() {
        return Ok(PolicyKind::Managed);
    }
    if is_intrinsic_if(policy) {
        let items = &policy["Fn::If"];
        let Some(items) = items.as_array().filter(|a| a.len() == 3) else {
            return Err(Cause::invalid_template("Fn::If requires 3 arguments").into());
        };
        let (a, b) = (
            kind(&items[1], with_templates)?,
            kind(&items[2], with_templates)?,
        );
        if a == b {
            return Ok(a);
        }
        if is_intrinsic_no_value(&items[1]) {
            return Ok(b);
        }
        if is_intrinsic_no_value(&items[2]) {
            return Ok(a);
        }
        return Err(Cause::invalid_template(
            "Different policy types within the same Fn::If statement is unsupported. \
             Separate different policy types into different Fn::If statements",
        )
        .into());
    }
    if is_intrinsic(policy) {
        return Ok(PolicyKind::Managed);
    }
    if policy
        .as_object()
        .is_some_and(|m| m.contains_key("Statement"))
    {
        return Ok(PolicyKind::Statement);
    }
    if with_templates {
        if let Some(m) = policy.as_object().filter(|m| m.len() == 1) {
            if crate::plugins::policy_templates::has(m.keys().next().unwrap()) {
                return Ok(PolicyKind::Template);
            }
        }
    }
    Ok(PolicyKind::Unknown)
}

static BUNDLED: LazyLock<BTreeMap<String, BTreeMap<String, String>>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../data/aws_managed_policies.json"))
        .expect("bundled managed policies")
});

/// `_get_managed_policy_arn` (no caller map: `transform()` passes `None`).
pub fn managed_policy_arn(name: &str, ctx: &mut Ctx<'_>) -> String {
    if let Some(arn) = BUNDLED.get(ctx.partition).and_then(|m| m.get(name)) {
        return arn.clone();
    }
    if name.starts_with("arn:") {
        return name.to_owned();
    }
    ctx.loaded_managed_policies()
        .get(name)
        .cloned()
        .unwrap_or_else(|| name.to_owned())
}

/// `_convert_intrinsic_if_values`.
fn convert_if(
    mut v: Value,
    is_convertible: impl Fn(&Value) -> bool,
    mut convert: impl FnMut(Value) -> Value,
) -> Value {
    if let Some(items) = v.get_mut("Fn::If").and_then(Value::as_array_mut) {
        for i in [1, 2] {
            if is_convertible(&items[i]) {
                let x = std::mem::take(&mut items[i]);
                items[i] = convert(x);
            }
        }
    }
    v
}

/// Inputs to `construct_role_for_resource`.
pub struct RoleSpec<'a> {
    pub resource_logical_id: &'a str,
    pub attributes: Map<String, Value>,
    pub assume_role_policy_document: Value,
    pub policies: ResourcePolicies,
    pub managed_policy_arns: Vec<Value>,
    pub policy_documents: Vec<Value>,
    pub role_path: Option<Value>,
    pub permissions_boundary: Option<Value>,
    pub tags: Option<Value>,
}

/// `construct_role_for_resource`.
pub fn construct_role(spec: RoleSpec<'_>, ctx: &mut Ctx<'_>) -> TResult<CfnResource> {
    let role_id = format!("{}Role", spec.resource_logical_id);
    let mut role = CfnResource::with_attributes(&role_id, "AWS::IAM::Role", &spec.attributes);
    role.set("AssumeRolePolicyDocument", spec.assume_role_policy_document);
    let mut arns = spec.managed_policy_arns;
    let mut docs = spec.policy_documents;
    for (index, (data, kind)) in spec.policies.entries.into_iter().enumerate() {
        match kind {
            PolicyKind::Statement => {
                let name = format!("{role_id}Policy{index}");
                if is_intrinsic_if(&data) {
                    docs.push(convert_if(
                        data,
                        |v| !is_intrinsic_no_value(v),
                        |v| json!({"PolicyName": name, "PolicyDocument": v}),
                    ));
                } else {
                    docs.push(json!({"PolicyName": name, "PolicyDocument": data}));
                }
            }
            PolicyKind::Managed => {
                let arn = match data {
                    Value::String(s) => Value::from(managed_policy_arn(&s, ctx)),
                    d if is_intrinsic_if(&d) => convert_if(
                        d,
                        |v| !is_intrinsic_no_value(v) && v.is_string(),
                        |v| Value::from(managed_policy_arn(v.as_str().unwrap(), ctx)),
                    ),
                    d => d,
                };
                if !arns.contains(&arn) {
                    arns.push(arn);
                }
            }
            _ => {
                return Err(Cause::invalid_resource(
                    spec.resource_logical_id,
                    &format!("Policy at index {index} in the 'Policies' property is not valid"),
                )
                .into())
            }
        }
    }
    role.set("ManagedPolicyArns", Value::Array(arns));
    if !docs.is_empty() {
        role.set("Policies", Value::Array(docs));
    }
    role.set("Path", spec.role_path);
    role.set("PermissionsBoundary", spec.permissions_boundary);
    role.set("Tags", spec.tags);
    Ok(role)
}

/// `IAMRolePolicies.*` policy documents.
pub mod docs {
    use serde_json::{json, Value};

    pub fn assume_role_for(service: &str) -> Value {
        json!({"Version": "2012-10-17", "Statement": [
            {"Action": ["sts:AssumeRole"], "Effect": "Allow", "Principal": {"Service": [service]}}
        ]})
    }
    pub fn lambda_assume_role_policy() -> Value {
        assume_role_for("lambda.amazonaws.com")
    }
    pub fn dead_letter_queue_policy(action: &str, resource: &Value) -> Value {
        json!({"PolicyName": "DeadLetterQueuePolicy", "PolicyDocument": {"Version": "2012-10-17",
            "Statement": [{"Action": action, "Resource": resource, "Effect": "Allow"}]}})
    }
    fn simple(name: String, action: &str, resource: &Value) -> Value {
        json!({"PolicyName": name, "PolicyDocument": {"Statement": [
            {"Action": action, "Effect": "Allow", "Resource": resource}]}})
    }
    pub fn sqs_send_message(arn: &Value, logical_id: &str) -> Value {
        simple(format!("{logical_id}SQSPolicy"), "sqs:SendMessage", arn)
    }
    pub fn sns_publish(arn: &Value, logical_id: &str) -> Value {
        simple(format!("{logical_id}SNSPolicy"), "sns:publish", arn)
    }
    pub fn event_bus_put_events(arn: &Value, logical_id: &str) -> Value {
        simple(
            format!("{logical_id}EventBridgePolicy"),
            "events:PutEvents",
            arn,
        )
    }
    pub fn lambda_invoke_function(arn: &Value, logical_id: &str) -> Value {
        simple(
            format!("{logical_id}LambdaPolicy"),
            "lambda:InvokeFunction",
            arn,
        )
    }
    pub fn s3_send_event_payload(arn: &Value, logical_id: &str) -> Value {
        json!({"PolicyName": format!("{logical_id}S3Policy"), "PolicyDocument": {"Statement": [
            {"Action": "s3:PutObject", "Effect": "Allow", "Resource": {"Fn::Join": ["/", [arn, "*"]]}},
            {"Action": "s3:ListBucket", "Effect": "Allow", "Resource": arn}]}})
    }
}
