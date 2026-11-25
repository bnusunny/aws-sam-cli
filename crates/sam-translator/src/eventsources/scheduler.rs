//! `ScheduleV2` event source (upstream `model/eventsources/scheduler.py`).

use serde_json::{json, Map, Value};

use crate::error::{Cause, TResult};
use crate::eventsources::{EventCtx, EventKind};
use crate::model::{prop, prop_strict, CfnResource, Parsed, V};
use crate::policies::docs;
use crate::translator::Ctx;
use crate::util::truthy;

pub static KIND: EventKind = EventKind {
    event_type: "ScheduleV2",
    properties: &[
        prop("PermissionsBoundary", false, V::Str),
        prop("ScheduleExpression", true, V::Str),
        prop("FlexibleTimeWindow", false, V::Dict),
        prop("Name", false, V::Str),
        prop("State", false, V::Str),
        prop("Description", false, V::Str),
        prop("StartDate", false, V::Str),
        prop("EndDate", false, V::Str),
        prop("ScheduleExpressionTimezone", false, V::Str),
        prop("GroupName", false, V::Str),
        prop("KmsKeyArn", false, V::Str),
        prop("Input", false, V::Str),
        prop("RoleArn", false, V::Str),
        prop("DeadLetterConfig", false, V::Dict),
        prop("RetryPolicy", false, V::Dict),
        prop_strict("OmitName", false, V::Bool),
    ],
    link: None,
    translate,
};

/// `_SchedulerScheduleTargetType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetType {
    Function,
    StateMachine,
}

fn invalid<T>(id: &str, msg: &str) -> TResult<T> {
    Err(Cause::invalid_event(Some(id), msg).into())
}

fn translate(
    p: &mut Parsed,
    ectx: &mut EventCtx<'_>,
    _ctx: &mut Ctx<'_>,
) -> TResult<Vec<CfnResource>> {
    let f = ectx.function;
    to_cloudformation(p, TargetType::Function, &f.arn, &f.passthrough_attributes())
}

/// `SchedulerEventSource.to_cloudformation` for a target with runtime attribute `arn`
/// and pass-through attributes `attrs`.
pub fn to_cloudformation(
    p: &Parsed,
    target_type: TargetType,
    target_arn: &Value,
    attrs: &Map<String, Value>,
) -> TResult<Vec<CfnResource>> {
    let mut resources = Vec::new();
    let mut schedule = construct_schedule_without_target(p, attrs)?;

    let mut dlq_queue_arn: Option<Value> = None;
    let mut dlq_resources = Vec::new();
    let dlq = p.get("DeadLetterConfig").cloned();
    if let Some(dlq) = &dlq {
        validate_dlq_config(&p.logical_id, dlq)?;
        let (arn, r) = dlq_queue_arn_and_resources(p, dlq, attrs)?;
        dlq_queue_arn = Some(arn);
        dlq_resources = r;
    }

    let mut role = None;
    let execution_role_arn = match p.get("RoleArn").filter(|v| truthy(v)) {
        Some(arn) => arn.clone(),
        None => {
            let r =
                construct_execution_role(p, target_type, target_arn, attrs, dlq_queue_arn.as_ref());
            let arn = r.get_att("Arn");
            role = Some(r);
            arn
        }
    };

    let mut target = Map::new();
    target.insert("Arn".into(), target_arn.clone());
    target.insert("RoleArn".into(), execution_role_arn);
    if let Some(input) = p.get("Input") {
        target.insert("Input".into(), input.clone());
    }
    if dlq.is_some() {
        target.insert(
            "DeadLetterConfig".into(),
            json!({"Arn": dlq_queue_arn.unwrap_or(Value::Null)}),
        );
    }
    if let Some(rp) = p.get("RetryPolicy") {
        target.insert("RetryPolicy".into(), rp.clone());
    }
    schedule.set("Target", Value::Object(target));

    resources.push(schedule);
    resources.extend(dlq_resources);
    resources.extend(role);
    Ok(resources)
}

/// `_construct_scheduler_schedule_without_target`.
fn construct_schedule_without_target(
    p: &Parsed,
    attrs: &Map<String, Value>,
) -> TResult<CfnResource> {
    let mut s = CfnResource::with_attributes(&p.logical_id, "AWS::Scheduler::Schedule", attrs);
    s.set("ScheduleExpression", p.get("ScheduleExpression").cloned());
    if p.truthy("State") {
        s.set("State", p.get("State").cloned());
    }
    if p.truthy("OmitName") {
        if p.truthy("Name") {
            return invalid(&p.logical_id, "Name cannot be set when OmitName is True");
        }
    } else {
        let name = match p.get("Name").filter(|v| truthy(v)) {
            Some(n) => n.clone(),
            None => Value::from(p.logical_id.clone()),
        };
        s.set("Name", name);
    }
    s.set("Description", p.get("Description").cloned());
    let window = match p.get("FlexibleTimeWindow").filter(|v| truthy(v)) {
        Some(w) => w.clone(),
        None => json!({"Mode": "OFF"}),
    };
    s.set("FlexibleTimeWindow", window);
    for name in [
        "StartDate",
        "EndDate",
        "ScheduleExpressionTimezone",
        "GroupName",
        "KmsKeyArn",
    ] {
        s.set(name, p.get(name).cloned());
    }
    Ok(s)
}

/// `_construct_execution_role`.
fn construct_execution_role(
    p: &Parsed,
    target_type: TargetType,
    target_arn: &Value,
    attrs: &Map<String, Value>,
    dlq_queue_arn: Option<&Value>,
) -> CfnResource {
    let policy = match target_type {
        TargetType::Function => docs::lambda_invoke_function(target_arn, &p.logical_id),
        TargetType::StateMachine => json!({
            "PolicyName": format!("{}StartExecutionPolicy", p.logical_id),
            "PolicyDocument": {"Statement": [
                {"Action": "states:StartExecution", "Effect": "Allow", "Resource": target_arn}
            ]}
        }),
    };
    // LogicalIdGenerator(logical_id + "Role").gen() without data is just the prefix.
    let mut role =
        CfnResource::with_attributes(format!("{}Role", p.logical_id), "AWS::IAM::Role", attrs);
    role.set(
        "AssumeRolePolicyDocument",
        docs::assume_role_for("scheduler.amazonaws.com"),
    );
    let mut policies = vec![policy];
    if let Some(arn) = dlq_queue_arn.filter(|v| truthy(v)) {
        policies.push(docs::sqs_send_message(arn, &p.logical_id));
    }
    role.set("Policies", Value::Array(policies));
    if p.truthy("PermissionsBoundary") {
        role.set("PermissionsBoundary", p.get("PermissionsBoundary").cloned());
    }
    role
}

// shortcut: duplicate of eventbridge.rs DLQ helper, dedupe after merge
/// `EventBridgeRuleUtils.validate_dlq_config`.
fn validate_dlq_config(source_logical_id: &str, dlq: &Value) -> TResult<()> {
    let has = |k: &str| dlq.as_object().is_some_and(|m| m.contains_key(k));
    let (is_arn_defined, is_type_defined) = (has("Arn"), has("Type"));
    if is_arn_defined && is_type_defined {
        return invalid(
            source_logical_id,
            "You can either define 'Arn' or 'Type' property of DeadLetterConfig.",
        );
    }
    if is_type_defined && dlq.get("Type").and_then(Value::as_str) != Some("SQS") {
        return invalid(
            source_logical_id,
            "The only valid value for 'Type' property of DeadLetterConfig is 'SQS'.",
        );
    }
    if !is_arn_defined && !is_type_defined {
        return invalid(
            source_logical_id,
            "No 'Arn' or 'Type' property provided for DeadLetterConfig.",
        );
    }
    Ok(())
}

/// `_get_dlq_queue_arn_and_resources` (a bare queue, no queue policy).
fn dlq_queue_arn_and_resources(
    p: &Parsed,
    dlq: &Value,
    attrs: &Map<String, Value>,
) -> TResult<(Value, Vec<CfnResource>)> {
    if let Some(arn) = dlq.get("Arn").filter(|v| !v.is_null()) {
        return Ok((arn.clone(), vec![]));
    }
    let queue_logical_id = dlq.get("QueueLogicalId").filter(|v| !v.is_null());
    let id = match queue_logical_id {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(Value::String(_)) => format!("{}Queue", p.logical_id),
        Some(_) => return invalid(&p.logical_id, "QueueLogicalId must be a string"),
        None => format!("{}Queue", p.logical_id),
    };
    let queue = CfnResource::with_attributes(id, "AWS::SQS::Queue", attrs);
    Ok((queue.get_att("Arn"), vec![queue]))
}
