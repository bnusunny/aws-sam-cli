//! Push event sources (upstream `model/eventsources/push.py`): Schedule,
//! CloudWatchEvent, EventBridgeRule, S3, SNS, AlexaSkill, IoTRule, Cognito.
//! (Api and HttpApi are ported with the API generators.)

use serde_json::{json, Map, Value};

use crate::error::{Cause, Error, TResult};
use crate::eventsources::eventbridge;
use crate::eventsources::{construct_permission, EventCtx, EventKind, FunctionTarget};
use crate::model::{
    self, expect, pass, prop, prop_strict, At, CfnResource, Expected, Parsed, PropSpec, V,
};
use crate::translator::Ctx;
use crate::util::truthy;

const CONDITION: &str = "Condition";
const EVENT_RULE_LAMBDA_TARGET_SUFFIX: &str = "LambdaTarget";
const STR_OR_STR_LIST: V = V::OneOf(&[V::Str, V::ListOf(&V::Str)]);

fn cloned(p: &Parsed, name: &str) -> Option<Value> {
    p.get(name).cloned()
}

/// `Resource.from_dict(logical_id, resource_dict)` for a plain CloudFormation resource
/// class whose properties are all `GeneratedProperty()` (`S3Bucket`, `CognitoUserPool`).
fn cfn_from_dict(
    logical_id: &str,
    resource_type: &str,
    specs: &[PropSpec],
    dict: &Value,
) -> TResult<CfnResource> {
    model::validate_logical_id(logical_id)?;
    let dict = dict.as_object().cloned().unwrap_or_default();
    model::validate_resource_dict(logical_id, resource_type, &dict)?;
    let props = dict
        .get("Properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let parsed = model::assign_and_validate(logical_id, resource_type, specs, &props, &dict)?;
    let mut r = CfnResource::with_attributes(logical_id, resource_type, &parsed.attributes);
    for (k, v) in parsed.props {
        r.set(&k, v);
    }
    r.depends_on = parsed.depends_on;
    Ok(r)
}

// ---------------------------------------------------------------------------------------
// Schedule / CloudWatchEvent / EventBridgeRule.

pub static SCHEDULE: EventKind = EventKind {
    event_type: "Schedule",
    properties: &[
        prop("Schedule", true, V::Str),
        prop("RuleName", false, V::Str),
        prop("Input", false, V::Str),
        prop("Enabled", false, V::Bool),
        prop("State", false, V::Str),
        prop("Name", false, V::Str),
        prop("Description", false, V::Str),
        prop("DeadLetterConfig", false, V::Dict),
        prop("RetryPolicy", false, V::Dict),
    ],
    link: None,
    translate: schedule,
};

const CLOUD_WATCH_EVENT_PROPS: &[PropSpec] = &[
    prop("EventBusName", false, V::Str),
    prop("RuleName", false, V::Str),
    prop("Pattern", false, V::Dict),
    prop("DeadLetterConfig", false, V::Dict),
    prop("RetryPolicy", false, V::Dict),
    prop("Input", false, V::Str),
    prop("InputPath", false, V::Str),
    prop("Target", false, V::Dict),
    prop("Enabled", false, V::Bool),
    prop("State", false, V::Str),
    prop("InputTransformer", false, V::Dict),
];

pub static CLOUD_WATCH_EVENT: EventKind = EventKind {
    event_type: "CloudWatchEvent",
    properties: CLOUD_WATCH_EVENT_PROPS,
    link: None,
    translate: cloud_watch_event,
};

/// `EventBridgeRule(CloudWatchEvent)`: same properties and translation.
pub static EVENT_BRIDGE_RULE: EventKind = EventKind {
    event_type: "EventBridgeRule",
    properties: CLOUD_WATCH_EVENT_PROPS,
    link: None,
    translate: cloud_watch_event,
};

const EVENTS_PRINCIPAL: &str = "events.amazonaws.com";

/// The `State`/`Enabled` handling shared by Schedule and CloudWatchEvent.
fn set_rule_state(p: &Parsed, rule: &mut CfnResource) -> TResult<()> {
    let enabled = p.get("Enabled");
    if p.truthy("State") && enabled.is_some() {
        return Err(Cause::invalid_event(
            Some(p.event_id()),
            "State and Enabled Properties cannot both be specified.",
        )
        .into());
    }
    if p.truthy("State") {
        rule.set("State", cloned(p, "State"));
    }
    if let Some(e) = enabled {
        let state = if truthy(e) { "ENABLED" } else { "DISABLED" };
        rule.set("State", Value::from(state));
    }
    Ok(())
}

/// The `DeadLetterConfig` branch shared by Schedule and CloudWatchEvent: the DLQ ARN
/// for the target; generated queue resources go to `resources`.
fn rule_dlq(
    p: &Parsed,
    source_arn: &Value,
    attrs: &Map<String, Value>,
    resources: &mut Vec<CfnResource>,
) -> TResult<Option<Value>> {
    let Some(dlc) = p.get("DeadLetterConfig") else {
        return Ok(None);
    };
    eventbridge::validate_dlq_config(&p.logical_id, dlc)?;
    let (arn, dlq) =
        eventbridge::get_dlq_queue_arn_and_resources(&p.logical_id, dlc, source_arn, attrs)?;
    resources.extend(dlq);
    Ok(Some(arn))
}

fn events_permission(p: &Parsed, f: &FunctionTarget, source_arn: Value) -> CfnResource {
    construct_permission(
        p,
        f,
        EVENTS_PRINCIPAL,
        Some(source_arn),
        None,
        "",
        None,
        None,
    )
}

fn default_target_id(p: &Parsed) -> Value {
    Value::from(eventbridge::generate_valid_target_id(
        &p.logical_id,
        EVENT_RULE_LAMBDA_TARGET_SUFFIX,
    ))
}

fn schedule(p: &mut Parsed, e: &mut EventCtx<'_>, _: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    let f = e.function;
    let attrs = f.passthrough_attributes();
    let mut rule = CfnResource::with_attributes(&p.logical_id, "AWS::Events::Rule", &attrs);
    rule.set("ScheduleExpression", cloned(p, "Schedule"));
    set_rule_state(p, &mut rule)?;
    rule.set("Name", cloned(p, "Name"));
    rule.set("Description", cloned(p, "Description"));
    let source_arn = rule.get_att("Arn");
    let mut dlq_resources = vec![];
    let dlq_arn = rule_dlq(p, &source_arn, &attrs, &mut dlq_resources)?;

    let mut target = Map::new();
    target.insert("Arn".into(), f.arn.clone());
    target.insert("Id".into(), default_target_id(p));
    if let Some(i) = p.get("Input") {
        target.insert("Input".into(), i.clone());
    }
    if p.get("DeadLetterConfig").is_some() {
        target.insert("DeadLetterConfig".into(), json!({ "Arn": dlq_arn }));
    }
    if let Some(r) = p.get("RetryPolicy") {
        target.insert("RetryPolicy".into(), r.clone());
    }
    rule.set("Targets", json!([target]));

    let permission = events_permission(p, f, source_arn);
    let mut out = vec![rule];
    out.extend(dlq_resources);
    out.push(permission);
    Ok(out)
}

fn cloud_watch_event(
    p: &mut Parsed,
    e: &mut EventCtx<'_>,
    _: &mut Ctx<'_>,
) -> TResult<Vec<CfnResource>> {
    let f = e.function;
    let attrs = f.passthrough_attributes();
    let mut resources = vec![];
    let mut rule = CfnResource::with_attributes(&p.logical_id, "AWS::Events::Rule", &attrs);
    rule.set("EventBusName", cloned(p, "EventBusName"));
    rule.set("EventPattern", cloned(p, "Pattern"));
    rule.set("Name", cloned(p, "RuleName"));
    let source_arn = rule.get_att("Arn");
    let dlq_arn = rule_dlq(p, &source_arn, &attrs, &mut resources)?;
    set_rule_state(p, &mut rule)?;

    let target_id = match p
        .get("Target")
        .filter(|t| truthy(t))
        .and_then(|t| t.get("Id"))
    {
        Some(id) => id.clone(),
        None => default_target_id(p),
    };
    let mut target = Map::new();
    target.insert("Arn".into(), f.arn.clone());
    target.insert("Id".into(), target_id);
    for name in ["Input", "InputPath"] {
        if let Some(v) = p.get(name) {
            target.insert(name.into(), v.clone());
        }
    }
    if p.get("DeadLetterConfig").is_some() {
        target.insert("DeadLetterConfig".into(), json!({ "Arn": dlq_arn }));
    }
    for name in ["RetryPolicy", "InputTransformer"] {
        if let Some(v) = p.get(name) {
            target.insert(name.into(), v.clone());
        }
    }
    rule.set("Targets", json!([target]));

    resources.push(rule);
    resources.push(events_permission(p, f, source_arn));
    Ok(resources)
}

// ---------------------------------------------------------------------------------------
// S3.

pub static S3: EventKind = EventKind {
    event_type: "S3",
    properties: &[
        prop("Bucket", true, V::Str),
        prop_strict("Events", true, STR_OR_STR_LIST),
        prop("Filter", false, V::DictOf(&V::Str, &V::Str)),
    ],
    link: Some(s3_link),
    translate: s3,
};

/// `S3Bucket.property_types`.
const S3_BUCKET_PROPS: &[PropSpec] = &[
    pass("AccessControl"),
    pass("AccelerateConfiguration"),
    pass("AnalyticsConfigurations"),
    pass("BucketEncryption"),
    pass("BucketName"),
    pass("CorsConfiguration"),
    pass("IntelligentTieringConfigurations"),
    pass("InventoryConfigurations"),
    pass("LifecycleConfiguration"),
    pass("LoggingConfiguration"),
    pass("MetricsConfigurations"),
    pass("NotificationConfiguration"),
    pass("ObjectLockConfiguration"),
    pass("ObjectLockEnabled"),
    pass("OwnershipControls"),
    pass("PublicAccessBlockConfiguration"),
    pass("ReplicationConfiguration"),
    pass("Tags"),
    pass("VersioningConfiguration"),
    pass("WebsiteConfiguration"),
];

/// `resources_to_link` for events that `Ref` a resource of the same template
/// (S3 buckets, Cognito user pools): `{key: resource, key_id: id}`.
fn link_ref(
    p: &Parsed,
    ctx: &Ctx<'_>,
    prop_name: &str,
    key: &str,
    not_str: (&str, &str),
    missing: &str,
) -> TResult<Map<String, Value>> {
    if let Some(r) = p.get(prop_name).and_then(|b| b.get("Ref")) {
        let Some(id) = r.as_str() else {
            return Err(Cause::invalid_event(Some(not_str.0), not_str.1).into());
        };
        if let Some(res) = ctx.sam_resources().get(id) {
            let mut m = Map::new();
            m.insert(key.into(), res.clone());
            m.insert(format!("{key}_id"), Value::from(id));
            return Ok(m);
        }
    }
    Err(Cause::invalid_event(Some(p.event_id()), missing).into())
}

fn s3_link(p: &Parsed, ctx: &Ctx<'_>) -> TResult<Map<String, Value>> {
    link_ref(
        p,
        ctx,
        "Bucket",
        "bucket",
        (
            p.event_id(),
            "'Ref' value in S3 events is not a valid string.",
        ),
        "S3 events must reference an S3 bucket in the same template.",
    )
}

/// The linked resource's id. Its dict is read from (and mutated in) `sam_template`,
/// since upstream's `resources_to_link` hands it out by reference.
fn linked_id(e: &EventCtx<'_>, key: &str) -> String {
    e.linked
        .get(key)
        .and_then(Value::as_str)
        .expect("linked by resources_to_link")
        .to_owned()
}

fn s3(p: &mut Parsed, e: &mut EventCtx<'_>, ctx: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    let f = e.function;
    let bucket_id = linked_id(e, "bucket_id");
    let permission = construct_permission(
        p,
        f,
        "s3.amazonaws.com",
        None,
        Some(json!({"Ref": "AWS::AccountId"})),
        "",
        None,
        None,
    );
    let bucket = ctx
        .sam_resources_mut()
        .get_mut(&bucket_id)
        .expect("linked bucket exists");
    if let Some(cond) = permission.attributes.get(CONDITION) {
        depend_on_lambda_permissions_using_tag(bucket, &bucket_id, &permission.logical_id, cond)?;
    } else {
        depend_on_lambda_permissions(p, bucket, &permission.logical_id)?;
    }
    inject_notification_configuration(p, f, bucket, &bucket_id)?;
    let out_bucket = cfn_from_dict(&bucket_id, "AWS::S3::Bucket", S3_BUCKET_PROPS, bucket)?;
    Ok(vec![permission, out_bucket])
}

/// `_depend_on_lambda_permissions`: `DependsOn = list(set(DependsOn) | {permission})`.
fn depend_on_lambda_permissions(
    p: &Parsed,
    bucket: &mut Value,
    permission_id: &str,
) -> TResult<()> {
    let items: Vec<Value> = match bucket.get("DependsOn") {
        None => vec![],
        Some(Value::String(s)) => vec![Value::from(s.clone())],
        // set(list) needs hashable items.
        Some(Value::Array(a)) if a.iter().all(|v| !v.is_array() && !v.is_object()) => a.clone(),
        // set(dict) is the set of its keys.
        Some(Value::Object(m)) => m.keys().map(|k| Value::from(k.clone())).collect(),
        Some(_) => {
            return Err(Cause::invalid_resource(
                &p.logical_id,
                "Invalid type for field 'DependsOn'. Expected a string or list of strings.",
            )
            .into())
        }
    };
    let mut set: Vec<Value> = vec![];
    for v in items.into_iter().chain([Value::from(permission_id)]) {
        if !set.contains(&v) {
            set.push(v);
        }
    }
    bucket["DependsOn"] = Value::Array(set);
    Ok(())
}

/// `d.get(key)`, first setting `d[key] = default` when it is missing or `None`.
fn get_or_default<'v>(d: &'v mut Value, key: &str, default: Value) -> &'v mut Value {
    let m = d.as_object_mut().expect("checked to be a map");
    let slot = m.entry(key).or_insert(Value::Null);
    if slot.is_null() {
        *slot = default;
    }
    slot
}

fn not_a_map(id: &str, what: &str) -> Error {
    Cause::invalid_resource(id, &format!("{what} should be a map.")).into()
}

/// `_depend_on_lambda_permissions_using_tag`.
fn depend_on_lambda_permissions_using_tag(
    bucket: &mut Value,
    bucket_id: &str,
    permission_id: &str,
    condition: &Value,
) -> TResult<()> {
    let props = get_or_default(bucket, "Properties", json!({}));
    if !props.is_object() {
        return Err(not_a_map(bucket_id, "Properties"));
    }
    let tags = get_or_default(props, "Tags", json!([]));
    expect(
        Some(tags),
        At::Resource(bucket_id),
        "Tags",
        Expected::List,
        None,
    )?;
    let mut dep = Map::new();
    dep.insert(
        format!("sam:ConditionalDependsOn:{permission_id}"),
        json!({"Fn::If": [condition, {"Ref": permission_id}, "no dependency"]}),
    );
    tags.as_array_mut()
        .expect("checked")
        .extend(model::tag_list(Some(&dep)));
    Ok(())
}

/// `_inject_notification_configuration`.
fn inject_notification_configuration(
    p: &Parsed,
    f: &FunctionTarget,
    bucket: &mut Value,
    bucket_id: &str,
) -> TResult<()> {
    let mut base = Map::new();
    base.insert("Function".into(), f.arn.clone());
    if let Some(filter) = p.get("Filter") {
        base.insert("Filter".into(), filter.clone());
    }
    let event_types: Vec<Value> = match p.get("Events") {
        Some(Value::Array(a)) => a.clone(),
        Some(v) => vec![v.clone()],
        None => vec![],
    };
    let mappings: Vec<Value> = event_types
        .into_iter()
        .map(|t| {
            let mut ev = base.clone();
            ev.insert("Event".into(), t);
            let ev = Value::Object(ev);
            match f.attributes.get(CONDITION) {
                Some(c) => json!({"Fn::If": [c, ev, {"Ref": "AWS::NoValue"}]}),
                None => ev,
            }
        })
        .collect();

    let b = bucket.as_object_mut().expect("resources are maps");
    let props = b.entry("Properties").or_insert_with(|| json!({}));
    expect(
        Some(props),
        At::Resource(bucket_id),
        "",
        Expected::Map,
        Some("Properties should be a map."),
    )?;
    let nc = get_or_default(props, "NotificationConfiguration", json!({}));
    expect(
        Some(nc),
        At::Resource(bucket_id),
        "NotificationConfiguration",
        Expected::Map,
        None,
    )?;
    let lc = get_or_default(nc, "LambdaConfigurations", json!([]));
    let Some(lc) = lc.as_array_mut() else {
        return Err(Cause::invalid_resource(
            bucket_id,
            "Invalid type for LambdaConfigurations. Must be a list.",
        )
        .into());
    };
    for m in mappings {
        if !lc.contains(&m) {
            lc.push(m);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// SNS.

pub static SNS: EventKind = EventKind {
    event_type: "SNS",
    properties: &[
        prop("Topic", true, V::Str),
        prop("Region", false, V::Str),
        pass("FilterPolicy"),
        pass("FilterPolicyScope"),
        prop("SqsSubscription", false, V::OneOf(&[V::Bool, V::Dict])),
        prop("RedrivePolicy", false, V::Dict),
    ],
    link: None,
    translate: sns,
};

fn sns(p: &mut Parsed, e: &mut EventCtx<'_>, ctx: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    let f = e.function;
    let topic = cloned(p, "Topic").unwrap_or(Value::Null);
    let sqs = p.get("SqsSubscription").cloned();
    let Some(sqs) = sqs.filter(truthy) else {
        let subscription = sns_subscription(p, "lambda", f.arn.clone(), &topic, f);
        let permission =
            construct_permission(p, f, "sns.amazonaws.com", Some(topic), None, "", None, None);
        return Ok(vec![permission, subscription]);
    };
    let attrs = f.passthrough_attributes();
    if sqs.is_boolean() {
        let fifo = check_fifo_topic(&topic, ctx)?;
        let mut queue = CfnResource::with_attributes(
            format!("{}Queue", p.logical_id),
            "AWS::SQS::Queue",
            &attrs,
        );
        if truthy(&fifo) {
            queue.set("FifoQueue", fifo);
        }
        let queue_arn = queue.get_att("Arn");
        let queue_url = queue.ref_();
        let policy = eventbridge::sqs_queue_policy(
            &format!("{}QueuePolicy", p.logical_id),
            eventbridge::sns_topic_send_message_role_policy(&topic, &queue_arn),
            queue_url,
            &attrs,
        )?;
        let subscription = sns_subscription(p, "sqs", queue_arn.clone(), &topic, f);
        let mut out = sqs_event_source_mapping(p, e, ctx, queue_arn, None)?;
        out.push(queue);
        out.push(policy);
        out.push(subscription);
        return Ok(out);
    }

    let sqs = expect(
        Some(&sqs),
        At::Event(p.event_id()),
        "SqsSubscription",
        Expected::Map,
        None,
    )?;
    let queue_arn = sqs.get("QueueArn").filter(|v| truthy(v)).cloned();
    let queue_url = sqs.get("QueueUrl").filter(|v| truthy(v)).cloned();
    let (Some(queue_arn), Some(queue_url)) = (queue_arn, queue_url) else {
        return Err(
            Cause::invalid_event(Some(p.event_id()), "No QueueARN or QueueURL provided.").into(),
        );
    };
    let policy_id = match sqs.get("QueuePolicyLogicalId").filter(|v| truthy(v)) {
        Some(Value::String(s)) => s.clone(),
        // `SQSQueuePolicy(logical_id)` rejects a non-string id.
        Some(other) => {
            return Err(Cause::invalid_resource(
                &crate::pyrepr::str_(other),
                "Logical ids must be alphanumeric.",
            )
            .into())
        }
        None => format!("{}QueuePolicy", p.logical_id),
    };
    let batch_size = sqs.get("BatchSize").cloned();
    let policy = eventbridge::sqs_queue_policy(
        &policy_id,
        eventbridge::sns_topic_send_message_role_policy(&topic, &queue_arn),
        queue_url,
        &attrs,
    )?;
    let subscription = sns_subscription(p, "sqs", queue_arn.clone(), &topic, f);
    let mut out = sqs_event_source_mapping(p, e, ctx, queue_arn, batch_size)?;
    out.push(policy);
    out.push(subscription);
    Ok(out)
}

/// `_check_fifo_topic(get_logical_id_from_intrinsic(Topic), original_template, resolver)`.
fn check_fifo_topic(topic: &Value, ctx: &Ctx<'_>) -> TResult<Value> {
    let Some(topic_id) = logical_id_from_intrinsic(topic).filter(|t| !t.is_empty()) else {
        return Ok(Value::Bool(false));
    };
    let fifo = ctx
        .sam_template
        .get("Resources")
        .and_then(|r| r.get(topic_id))
        .and_then(|r| r.get("Properties"))
        .and_then(|p| p.get("FifoTopic"))
        .cloned()
        .unwrap_or(Value::Bool(false));
    ctx.intrinsics.resolved(&fifo)
}

/// `get_logical_id_from_intrinsic`.
fn logical_id_from_intrinsic(v: &Value) -> Option<&str> {
    if !sam_template::intrinsics::is_intrinsic(v) {
        return None;
    }
    if let Some(Value::String(s)) = v.get("Ref") {
        return Some(s);
    }
    match v.get("Fn::GetAtt") {
        Some(Value::Array(a)) if a.len() == 2 => a[0].as_str(),
        Some(Value::String(s)) => {
            let tokens: Vec<&str> = s.split('.').collect();
            (tokens.len() == 2).then_some(tokens[0])
        }
        _ => None,
    }
}

/// `_inject_subscription`.
fn sns_subscription(
    p: &Parsed,
    protocol: &str,
    endpoint: Value,
    topic: &Value,
    f: &FunctionTarget,
) -> CfnResource {
    let mut s = CfnResource::with_attributes(
        &p.logical_id,
        "AWS::SNS::Subscription",
        &f.passthrough_attributes(),
    );
    s.set("Protocol", Value::from(protocol));
    s.set("Endpoint", endpoint);
    s.set("TopicArn", topic.clone());
    for name in [
        "Region",
        "FilterPolicy",
        "FilterPolicyScope",
        "RedrivePolicy",
    ] {
        s.set(name, cloned(p, name));
    }
    s
}

/// `_inject_sqs_event_source_mapping`: an `SQS` pull event built in code, then
/// translated by the pull event source.
fn sqs_event_source_mapping(
    p: &Parsed,
    e: &mut EventCtx<'_>,
    ctx: &mut Ctx<'_>,
    queue_arn: Value,
    batch_size: Option<Value>,
) -> TResult<Vec<CfnResource>> {
    let mut props = Map::new();
    props.insert("Queue".into(), queue_arn);
    let batch_size = batch_size.filter(truthy).unwrap_or(Value::from(10));
    props.insert("BatchSize".into(), batch_size);
    // Upstream always sets `Enabled = True`, ignoring `SqsSubscription.Enabled`.
    props.insert("Enabled".into(), Value::Bool(true));
    let mut esm = Parsed {
        logical_id: format!("{}EventSourceMapping", p.logical_id),
        relative_id: None,
        resource_type: "SQS".into(),
        props,
        depends_on: None,
        attributes: e.function.passthrough_attributes(),
    };
    (crate::eventsources::pull::SQS.translate)(&mut esm, e, ctx)
}

// ---------------------------------------------------------------------------------------
// AlexaSkill, IoTRule.

pub static ALEXA_SKILL: EventKind = EventKind {
    event_type: "AlexaSkill",
    properties: &[prop("SkillId", false, V::Str)],
    link: None,
    translate: alexa_skill,
};

fn alexa_skill(p: &mut Parsed, e: &mut EventCtx<'_>, _: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    Ok(vec![construct_permission(
        p,
        e.function,
        "alexa-appkit.amazon.com",
        None,
        None,
        "",
        cloned(p, "SkillId"),
        None,
    )])
}

pub static IOT_RULE: EventKind = EventKind {
    event_type: "IoTRule",
    properties: &[
        prop("Sql", true, V::Str),
        prop("AwsIotSqlVersion", false, V::Str),
    ],
    link: None,
    translate: iot_rule,
};

fn iot_rule(p: &mut Parsed, e: &mut EventCtx<'_>, ctx: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    let f = e.function;
    let arn = format!(
        "arn:{}:iot:${{AWS::Region}}:${{AWS::AccountId}}:rule/${{RuleName}}",
        ctx.partition
    );
    let source_arn = json!({"Fn::Sub": [arn, {"RuleName": {"Ref": p.logical_id}}]});
    let source_account = json!({"Fn::Sub": "${AWS::AccountId}"});
    let permission = construct_permission(
        p,
        f,
        "iot.amazonaws.com",
        Some(source_arn),
        Some(source_account),
        "",
        None,
        None,
    );
    let mut rule = CfnResource::with_attributes(
        &p.logical_id,
        "AWS::IoT::TopicRule",
        &f.passthrough_attributes(),
    );
    let mut payload = Map::new();
    payload.insert("Sql".into(), cloned(p, "Sql").unwrap_or(Value::Null));
    payload.insert("RuleDisabled".into(), Value::Bool(false));
    payload.insert(
        "Actions".into(),
        json!([{"Lambda": {"FunctionArn": f.arn}}]),
    );
    if let Some(v) = p.get("AwsIotSqlVersion").filter(|v| truthy(v)) {
        payload.insert("AwsIotSqlVersion".into(), v.clone());
    }
    rule.set("TopicRulePayload", Value::Object(payload));
    Ok(vec![permission, rule])
}

// ---------------------------------------------------------------------------------------
// Cognito.

pub static COGNITO: EventKind = EventKind {
    event_type: "Cognito",
    properties: &[
        prop("UserPool", true, V::Str),
        prop_strict("Trigger", true, STR_OR_STR_LIST),
    ],
    link: Some(cognito_link),
    translate: cognito,
};

/// `CognitoUserPool.property_types`.
const COGNITO_USER_POOL_PROPS: &[PropSpec] = &[
    pass("AccountRecoverySetting"),
    pass("AdminCreateUserConfig"),
    pass("AliasAttributes"),
    pass("AutoVerifiedAttributes"),
    pass("DeletionProtection"),
    pass("DeviceConfiguration"),
    pass("EmailAuthenticationMessage"),
    pass("EmailAuthenticationSubject"),
    pass("EmailConfiguration"),
    pass("EmailVerificationMessage"),
    pass("EmailVerificationSubject"),
    pass("EnabledMfas"),
    pass("LambdaConfig"),
    pass("MfaConfiguration"),
    pass("Policies"),
    pass("Schema"),
    pass("SmsAuthenticationMessage"),
    pass("SmsConfiguration"),
    pass("SmsVerificationMessage"),
    pass("UserAttributeUpdateSettings"),
    pass("UsernameAttributes"),
    pass("UsernameConfiguration"),
    pass("UserPoolAddOns"),
    pass("UserPoolName"),
    pass("UserPoolTags"),
    pass("UserPoolTier"),
    pass("VerificationMessageTemplate"),
    pass("WebAuthnRelyingPartyID"),
    pass("WebAuthnUserVerification"),
];

fn cognito_link(p: &Parsed, ctx: &Ctx<'_>) -> TResult<Map<String, Value>> {
    link_ref(
        p,
        ctx,
        "UserPool",
        "userpool",
        // Upstream reports this one against the event's logical id.
        (&p.logical_id, "Ref in Userpool is not a string."),
        "Cognito events must reference a Cognito UserPool in the same template.",
    )
}

fn cognito(p: &mut Parsed, e: &mut EventCtx<'_>, ctx: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    let f = e.function;
    let userpool_id = linked_id(e, "userpool_id");
    let prefix = format!("{}Cognito", f.logical_id);
    let permission = construct_permission(
        p,
        f,
        "cognito-idp.amazonaws.com",
        Some(json!({"Fn::GetAtt": [userpool_id, "Arn"]})),
        None,
        "",
        None,
        Some(&prefix),
    );
    let userpool = ctx
        .sam_resources_mut()
        .get_mut(&userpool_id)
        .expect("linked user pool exists");
    inject_lambda_config(p, f, userpool, &userpool_id)?;
    let out_pool = cfn_from_dict(
        &userpool_id,
        "AWS::Cognito::UserPool",
        COGNITO_USER_POOL_PROPS,
        userpool,
    )?;
    Ok(vec![permission, out_pool])
}

/// `_inject_lambda_config`.
fn inject_lambda_config(
    p: &Parsed,
    f: &FunctionTarget,
    userpool: &mut Value,
    userpool_id: &str,
) -> TResult<()> {
    let trigger = p.get("Trigger").cloned().unwrap_or(Value::Null);
    let triggers: Vec<Value> = match &trigger {
        Value::Array(a) => a.clone(),
        v => vec![v.clone()],
    };
    let props = get_or_default(userpool, "Properties", json!({}));
    if !props.is_object() {
        return Err(not_a_map(userpool_id, "Properties"));
    }
    let lc = get_or_default(props, "LambdaConfig", json!({}));
    expect(
        Some(lc),
        At::Resource(userpool_id),
        "LambdaConfig",
        Expected::Map,
        None,
    )?;
    let lc = lc.as_object_mut().expect("checked");
    for t in triggers {
        let key = crate::pyrepr::str_(&t);
        if lc.contains_key(&key) {
            return Err(Cause::invalid_event(
                Some(p.event_id()),
                &format!(
                    "Cognito trigger \"{}\" defined multiple times.",
                    crate::pyrepr::str_(&trigger)
                ),
            )
            .into());
        }
        lc.insert(key, f.arn.clone());
    }
    Ok(())
}
