//! StateMachine event sources (upstream `model/stepfunctions/events.py` plus
//! `model/eventsources/scheduler.py`) and their resolver (`SamStateMachine.event_resolver`).

use sam_template::logical_id::LogicalIdGenerator;
use serde_json::{json, Map, Value};

use crate::error::{Cause, TResult};
use crate::eventsources::eventbridge;
use crate::eventsources::scheduler::{self, TargetType};
use crate::model::{self, prop, prop_strict, CfnResource, Parsed, PropSpec, V};
use crate::policies::docs;
use crate::pyrepr;
use crate::resources::pyval::{self, Py};
use crate::resources::swagger::SwaggerEditor;
use crate::resources::{api_event, api_state};
use crate::translator::Ctx;
use crate::util::truthy;

const EVENT_RULE_SFN_TARGET_SUFFIX: &str = "StepFunctionsTarget";
const EVENTS_PRINCIPAL: &str = "events.amazonaws.com";

/// What an event connects to: the state machine, or its alias with
/// `UseAliasAsEventTarget` (both expose `arn` = `Ref` and the same pass-through attributes).
pub struct Target {
    pub logical_id: String,
    pub arn: Value,
    pub passthrough_attributes: Map<String, Value>,
    /// `resource_attributes["Condition"]`.
    pub condition: Option<Value>,
}

/// `to_cloudformation(resource=target, **kwargs)` keyword arguments.
pub struct Args<'a> {
    pub permissions_boundary: Option<&'a Value>,
    /// `resources_to_link` result.
    pub linked: Map<String, Value>,
}

type TranslateFn = fn(&mut Parsed, &Target, &Args<'_>, &mut Ctx<'_>) -> TResult<Vec<CfnResource>>;
type LinkFn = fn(&Parsed, &Ctx<'_>) -> TResult<Map<String, Value>>;

pub struct SfnEventKind {
    pub event_type: &'static str,
    pub properties: &'static [PropSpec],
    pub link: Option<LinkFn>,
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
    link: None,
    translate: schedule,
};
static CLOUD_WATCH_EVENT: SfnEventKind = SfnEventKind {
    event_type: "CloudWatchEvent",
    properties: CLOUD_WATCH_EVENT_PROPS,
    link: None,
    translate: cloud_watch_event,
};
static EVENT_BRIDGE_RULE: SfnEventKind = SfnEventKind {
    event_type: "EventBridgeRule",
    properties: CLOUD_WATCH_EVENT_PROPS,
    link: None,
    translate: cloud_watch_event,
};
static SCHEDULE_V2: SfnEventKind = SfnEventKind {
    event_type: "ScheduleV2",
    properties: scheduler::KIND.properties,
    link: None,
    translate: schedule_v2,
};
static API: SfnEventKind = SfnEventKind {
    event_type: "Api",
    properties: &[
        prop("Path", true, V::Str),
        prop("Method", true, V::Str),
        prop("RestApiId", true, V::Str),
        prop("Stage", false, V::Str),
        prop("Auth", false, V::Dict),
        prop_strict("UnescapeMappingTemplate", false, V::Bool),
    ],
    link: Some(api_link),
    translate: api,
};

static REGISTRY: &[&SfnEventKind] = &[
    &SCHEDULE,
    &CLOUD_WATCH_EVENT,
    &EVENT_BRIDGE_RULE,
    &API,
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
    p: &mut Parsed,
    target: &Target,
    args: &Args<'_>,
    _: &mut Ctx<'_>,
) -> TResult<Vec<CfnResource>> {
    let permissions_boundary = args.permissions_boundary;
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
    p: &mut Parsed,
    target: &Target,
    args: &Args<'_>,
    _: &mut Ctx<'_>,
) -> TResult<Vec<CfnResource>> {
    let permissions_boundary = args.permissions_boundary;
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
    p: &mut Parsed,
    target: &Target,
    _: &Args<'_>,
    _: &mut Ctx<'_>,
) -> TResult<Vec<CfnResource>> {
    scheduler::to_cloudformation(
        p,
        TargetType::StateMachine,
        &target.arn,
        &target.passthrough_attributes,
    )
}

const API_PRINCIPAL: &str = "apigateway.amazonaws.com";

/// `Api.resources_to_link` = `PushApi.resources_to_link_for_rest_api` (shared with the
/// Function `Api` event).
fn api_link(p: &Parsed, ctx: &Ctx<'_>) -> TResult<Map<String, Value>> {
    api_event::link_for_rest_api(ctx.sam_resources(), p.event_id(), p.get("RestApiId"))
}

/// `Api.to_cloudformation`.
fn api(
    p: &mut Parsed,
    target: &Target,
    args: &Args<'_>,
    ctx: &mut Ctx<'_>,
) -> TResult<Vec<CfnResource>> {
    if let Some(Value::String(m)) = p.get_mut("Method") {
        *m = m.to_lowercase();
    }
    let role = construct_role(p, target, args.permissions_boundary, API_PRINCIPAL);
    // shortcut: upstream calls `.get` on `explicit_api`, which is None (an AttributeError)
    // when RestApiId is not a plain string or Ref; treated here as "not managed".
    let api_id = args
        .linked
        .get("api_id")
        .and_then(Value::as_str)
        .filter(|_| args.linked.contains_key("explicit_api"));
    if let Some(api_id) = api_id {
        let mut api = api_state::load(ctx.sam_resources(), api_id);
        if api.get("__MANAGE_SWAGGER").is_some_and(Py::truthy) {
            add_swagger_integration(p, target, &role, &mut api, api_id, ctx)?;
            api_state::store(ctx.sam_resources_mut(), api_id, api);
        }
    }
    Ok(vec![role])
}

/// `_add_swagger_integration`.
fn add_swagger_integration(
    p: &Parsed,
    target: &Target,
    role: &CfnResource,
    api: &mut Py,
    api_id: &str,
    ctx: &mut Ctx<'_>,
) -> TResult<()> {
    let Some(body) = api
        .get("DefinitionBody")
        .filter(|b| **b != Py::None)
        .cloned()
    else {
        return Ok(());
    };
    let eid = p.event_id();
    let ev = Py::from_template(&Value::Object(p.props.clone()));
    let path = ev.get("Path").cloned().unwrap_or(Py::None);
    let method = ev.get("Method").cloned().unwrap_or(Py::None);
    let uri = pyval::fn_sub(
        Py::s("arn:${AWS::Partition}:apigateway:${AWS::Region}:states:action/StartExecution"),
        None,
    );
    let mut editor = SwaggerEditor::new(Some(&body))?;
    let ps = path.as_str().unwrap_or_default().to_owned();
    if editor.has_integration(&ps, &method)? {
        let ms = method.as_str().unwrap_or_default();
        return invalid(
            eid,
            &format!("API method \"{ms}\" defined multiple times for path \"{ps}\"."),
        );
    }
    let condition = target.condition.as_ref().map(Py::from_template);
    let request_template = if p.truthy("UnescapeMappingTemplate") {
        request_template_unescaped(&target.logical_id)
    } else {
        request_template(&target.logical_id)
    };
    editor.add_state_machine_integration(
        &path,
        &method,
        uri,
        pyval::get_att(Py::s(role.logical_id.clone()), "Arn"),
        Some(Py::from_plain(&request_template)),
        condition,
    )?;
    // `self.Stage`: never assigned for StateMachine events, so the event's own value.
    let stage = ev.get("Stage").cloned().unwrap_or(Py::None);
    if let Some(auth) = ev.get("Auth").filter(|a| a.truthy()) {
        api_event::add_auth_to_swagger(
            auth,
            api,
            api_id,
            eid,
            &method,
            &path,
            &stage,
            &mut editor,
            ctx,
        )?;
    }
    api.as_dict_mut()
        .unwrap()
        .set("DefinitionBody", editor.swagger());
    Ok(())
}

/// `_generate_request_template`: `fnSub(json.dumps({...}))`.
pub fn request_template(logical_id: &str) -> Value {
    json!({"application/json": {"Fn::Sub": format!(
        "{{\"input\": \"$util.escapeJavaScript($input.json('$'))\", \"stateMachineArn\": \"${{{logical_id}}}\"}}"
    )}})
}

/// `_generate_request_template_unescaped`.
pub fn request_template_unescaped(logical_id: &str) -> Value {
    json!({"application/json": {"Fn::Sub": format!(
        "{{\"input\": \"$util.escapeJavaScript($input.json('$')).replaceAll(\"\\\\'\",\"'\")\", \"stateMachineArn\": \"${{{logical_id}}}\"}}"
    )}})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_templates_match_upstream_text() {
        assert_eq!(
            request_template("SM")["application/json"]["Fn::Sub"],
            r#"{"input": "$util.escapeJavaScript($input.json('$'))", "stateMachineArn": "${SM}"}"#
        );
        assert_eq!(
            request_template_unescaped("SM")["application/json"]["Fn::Sub"],
            r#"{"input": "$util.escapeJavaScript($input.json('$')).replaceAll("\\'","'")", "stateMachineArn": "${SM}"}"#
        );
    }
}
