//! StateMachine event sources (upstream `model/stepfunctions/events.py` plus
//! `model/eventsources/scheduler.py`) and their resolver (`SamStateMachine.event_resolver`).

use sam_template::logical_id::LogicalIdGenerator;
use serde_json::{json, Map, Value};

use crate::error::{Cause, Error, TResult};
use crate::eventsources::eventbridge;
use crate::eventsources::scheduler::{self, TargetType};
use crate::model::{self, prop, prop_strict, CfnResource, Parsed, PropSpec, V};
use crate::policies::docs;
use crate::pyrepr;
use crate::translator::Ctx;
use crate::util::truthy;

const EVENT_RULE_SFN_TARGET_SUFFIX: &str = "StepFunctionsTarget";
const EVENTS_PRINCIPAL: &str = "events.amazonaws.com";

/// What an event connects to: the state machine, or its alias with
/// `UseAliasAsEventTarget` (both expose `arn` = `Ref` and the same pass-through attributes).
pub struct Target {
    pub arn: Value,
    pub passthrough_attributes: Map<String, Value>,
}

type TranslateFn = fn(&Parsed, &Target, Option<&Value>, &mut Ctx<'_>) -> TResult<Vec<CfnResource>>;

pub struct SfnEventKind {
    pub event_type: &'static str,
    pub properties: &'static [PropSpec],
    pub translate: TranslateFn,
}

const SCHEDULE_PROPS: &[PropSpec] = &[
    prop("Schedule", true, V::Str),
    prop("Input", false, V::Str),
    prop("Enabled", false, V::Bool),
    prop("State", false, V::Str),
    prop("Name", false, V::Str),
    prop("Description", false, V::Str),
    prop("DeadLetterConfig", false, V::Dict),
    prop("RetryPolicy", false, V::Dict),
    prop_strict("Target", false, V::Dict),
    prop_strict("RoleArn", false, V::Str),
];

const CLOUD_WATCH_EVENT_PROPS: &[PropSpec] = &[
    prop("EventBusName", false, V::Str),
    prop("RuleName", false, V::Str),
    prop("Pattern", false, V::Dict),
    prop("Input", false, V::Str),
    prop("InputPath", false, V::Str),
    prop("DeadLetterConfig", false, V::Dict),
    prop("RetryPolicy", false, V::Dict),
    prop("State", false, V::Str),
    prop_strict("Target", false, V::Dict),
    prop("InputTransformer", false, V::Dict),
];

static SCHEDULE: SfnEventKind = SfnEventKind {
    event_type: "Schedule",
    properties: SCHEDULE_PROPS,
    translate: schedule,
};
static CLOUD_WATCH_EVENT: SfnEventKind = SfnEventKind {
    event_type: "CloudWatchEvent",
    properties: CLOUD_WATCH_EVENT_PROPS,
    translate: cloud_watch_event,
};
static EVENT_BRIDGE_RULE: SfnEventKind = SfnEventKind {
    event_type: "EventBridgeRule",
    properties: CLOUD_WATCH_EVENT_PROPS,
    translate: cloud_watch_event,
};
static SCHEDULE_V2: SfnEventKind = SfnEventKind {
    event_type: "ScheduleV2",
    properties: scheduler::KIND.properties,
    translate: schedule_v2,
};

static REGISTRY: &[&SfnEventKind] = &[
    &SCHEDULE,
    &CLOUD_WATCH_EVENT,
    &EVENT_BRIDGE_RULE,
    &SCHEDULE_V2,
];

/// `event_resolver.resolve_resource_type(event_dict).from_dict(sm_id + event_id,
/// event_dict, event_id)`; `TypeError`/`AttributeError` come back as
/// `InvalidEventException(event_id)`.
pub fn from_dict(
    state_machine_id: &str,
    event_id: &str,
    event: &Value,
) -> TResult<(&'static SfnEventKind, Parsed)> {
    if !event.is_object() {
        return Err(Cause::invalid_event(
            Some(event_id),
            &format!(
                "'{}' object has no attribute 'get'",
                pyrepr::type_name(event)
            ),
        )
        .into());
    }
    let ty = event.get("Type");
    let kind = ty
        .and_then(Value::as_str)
        .and_then(|t| REGISTRY.iter().copied().find(|k| k.event_type == t));
    let Some(kind) = kind else {
        if ty.and_then(Value::as_str) == Some("Api") {
            // shortcut: the StateMachine `Api` event needs the REST API (SwaggerEditor,
            // implicit API); it lands with the Api item.
            return Err(Error::NotImplemented("Api state machine events".into()));
        }
        let shown = ty.map(pyrepr::str_).unwrap_or_else(|| "None".into());
        return Err(Cause::invalid_event(
            Some(event_id),
            &format!(
                "Resource dict has missing or invalid value for key Type. Event Type is: {shown}."
            ),
        )
        .into());
    };
    let logical_id = format!("{state_machine_id}{event_id}");
    model::validate_logical_id(&logical_id)?;
    let dict = event.as_object().cloned().unwrap_or_default();
    model::validate_resource_dict(&logical_id, kind.event_type, &dict)?;
    let props = dict
        .get("Properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut parsed =
        model::assign_and_validate(&logical_id, kind.event_type, kind.properties, &props, &dict)?;
    parsed.relative_id = Some(event_id.to_owned());
    Ok((kind, parsed))
}

fn invalid<T>(id: &str, msg: &str) -> TResult<T> {
    Err(Cause::invalid_event(Some(id), msg).into())
}

/// `EventSource._construct_role` (prefix `None`, suffix `""`).
fn construct_role(
    p: &Parsed,
    target: &Target,
    permissions_boundary: Option<&Value>,
    principal: &str,
) -> CfnResource {
    // "".isalnum() is False: LogicalIdGenerator(logical_id + "Role", "").gen().
    let role_id = LogicalIdGenerator::new(
        format!("{}Role", p.logical_id),
        Some(&Value::from("")),
        None,
    )
    .gen();
    let mut role =
        CfnResource::with_attributes(&role_id, "AWS::IAM::Role", &target.passthrough_attributes);
    role.set("AssumeRolePolicyDocument", docs::assume_role_for(principal));
    role.set(
        "Policies",
        json!([{
            "PolicyName": format!("{role_id}StartExecutionPolicy"),
            "PolicyDocument": {"Statement": [
                {"Action": "states:StartExecution", "Effect": "Allow", "Resource": target.arn}
            ]},
        }]),
    );
    if let Some(pb) = permissions_boundary.filter(|v| truthy(v)) {
        role.set("PermissionsBoundary", pb.clone());
    }
    role
}

/// The target `Id`: `Target.Id` if given, else `generate_valid_target_id`.
fn target_id(p: &Parsed) -> Value {
    // `Target.get("Id")` keeps an explicit null (`"Id" in self.Target`).
    match p
        .get("Target")
        .filter(|t| truthy(t))
        .and_then(|t| t.get("Id"))
    {
        Some(id) => id.clone(),
        None => Value::from(eventbridge::generate_valid_target_id(
            &p.logical_id,
            EVENT_RULE_SFN_TARGET_SUFFIX,
        )),
    }
}

/// The DLQ part shared by `Schedule` and `CloudWatchEvent`.
fn dead_letter_queue(
    p: &Parsed,
    rule: &CfnResource,
    attrs: &Map<String, Value>,
) -> TResult<(Option<Value>, Vec<CfnResource>)> {
    let Some(dlq) = p.get("DeadLetterConfig") else {
        return Ok((None, vec![]));
    };
    eventbridge::validate_dlq_config(&p.logical_id, dlq)?;
    let (arn, resources) = eventbridge::get_dlq_queue_arn_and_resources(
        &p.logical_id,
        dlq,
        &rule.get_att("Arn"),
        attrs,
    )?;
    Ok((Some(arn), resources))
}

/// `Schedule.to_cloudformation`.
fn schedule(
    p: &Parsed,
    target: &Target,
    permissions_boundary: Option<&Value>,
    _: &mut Ctx<'_>,
) -> TResult<Vec<CfnResource>> {
    let attrs = &target.passthrough_attributes;
    let mut rule = CfnResource::with_attributes(&p.logical_id, "AWS::Events::Rule", attrs);
    rule.set("ScheduleExpression", p.get("Schedule").cloned());
    let enabled = p.get("Enabled");
    if p.truthy("State") && enabled.is_some() {
        return invalid(
            p.event_id(),
            "State and Enabled Properties cannot both be specified.",
        );
    }
    if p.truthy("State") {
        rule.set("State", p.get("State").cloned());
    }
    if let Some(e) = enabled {
        rule.set(
            "State",
            Value::from(if truthy(e) { "ENABLED" } else { "DISABLED" }),
        );
    }
    rule.set("Name", p.get("Name").cloned());
    rule.set("Description", p.get("Description").cloned());

    let mut extra = Vec::new();
    let role_arn = match p.get("RoleArn") {
        None => {
            let role = construct_role(p, target, permissions_boundary, EVENTS_PRINCIPAL);
            let arn = role.get_att("Arn");
            extra.push(role);
            arn
        }
        Some(arn) => arn.clone(),
    };
    let (dlq_arn, dlq_resources) = dead_letter_queue(p, &rule, attrs)?;
    extra.extend(dlq_resources);

    let mut t = Map::new();
    t.insert("Arn".into(), target.arn.clone());
    t.insert("Id".into(), target_id(p));
    t.insert("RoleArn".into(), role_arn);
    if let Some(i) = p.get("Input") {
        t.insert("Input".into(), i.clone());
    }
    if p.get("DeadLetterConfig").is_some() {
        t.insert("DeadLetterConfig".into(), json!({"Arn": dlq_arn}));
    }
    if let Some(r) = p.get("RetryPolicy") {
        t.insert("RetryPolicy".into(), r.clone());
    }
    rule.set("Targets", json!([t]));

    let mut out = vec![rule];
    out.extend(extra);
    Ok(out)
}

/// `CloudWatchEvent.to_cloudformation` (also `EventBridgeRule`).
fn cloud_watch_event(
    p: &Parsed,
    target: &Target,
    permissions_boundary: Option<&Value>,
    _: &mut Ctx<'_>,
) -> TResult<Vec<CfnResource>> {
    let attrs = &target.passthrough_attributes;
    let mut rule = CfnResource::with_attributes(&p.logical_id, "AWS::Events::Rule", attrs);
    rule.set("EventBusName", p.get("EventBusName").cloned());
    rule.set("EventPattern", p.get("Pattern").cloned());
    rule.set("Name", p.get("RuleName").cloned());
    if p.truthy("State") {
        rule.set("State", p.get("State").cloned());
    }
    let role = construct_role(p, target, permissions_boundary, EVENTS_PRINCIPAL);
    let (dlq_arn, dlq_resources) = dead_letter_queue(p, &rule, attrs)?;

    let mut t = Map::new();
    t.insert("Arn".into(), target.arn.clone());
    t.insert("Id".into(), target_id(p));
    t.insert("RoleArn".into(), role.get_att("Arn"));
    for name in ["Input", "InputPath"] {
        if let Some(v) = p.get(name) {
            t.insert(name.into(), v.clone());
        }
    }
    if p.get("DeadLetterConfig").is_some() {
        t.insert("DeadLetterConfig".into(), json!({"Arn": dlq_arn}));
    }
    for name in ["RetryPolicy", "InputTransformer"] {
        if let Some(v) = p.get(name) {
            t.insert(name.into(), v.clone());
        }
    }
    rule.set("Targets", json!([t]));

    let mut out = vec![rule, role];
    out.extend(dlq_resources);
    Ok(out)
}

/// `SchedulerEventSource.to_cloudformation(resource=...)`.
fn schedule_v2(
    p: &Parsed,
    target: &Target,
    _: Option<&Value>,
    _: &mut Ctx<'_>,
) -> TResult<Vec<CfnResource>> {
    scheduler::to_cloudformation(
        p,
        TargetType::StateMachine,
        &target.arn,
        &target.passthrough_attributes,
    )
}
