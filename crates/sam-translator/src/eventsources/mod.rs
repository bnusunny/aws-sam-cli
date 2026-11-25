//! Function event sources (upstream `model/eventsources/{push,pull,scheduler,
//! cloudwatchlogs}.py`) and their registry (upstream `SamFunction.event_resolver`).
//!
//! # Adding an event type
//!
//! Write `pub static KIND: EventKind` in a module here (property table in upstream
//! order, optional `link` = `resources_to_link`, `translate` = `to_cloudformation`) and
//! add it to [`REGISTRY`]. `translate` gets the parsed event (`logical_id` is
//! `<Function><EventId>`, `relative_id` the event id), the [`EventCtx`] (the function or
//! alias the event targets, the execution role it may add policies to, the linked
//! resources) and the translator [`Ctx`].

pub mod cloudwatchlogs;
pub mod eventbridge;
pub mod pull;
pub mod push;
pub mod scheduler;

use serde_json::{Map, Value};

use crate::error::{Cause, Error, TResult};
use crate::model::{self, CfnResource, Parsed, PropSpec};
use crate::translator::Ctx;

/// What an event connects to: the Lambda function, or its alias when
/// `AutoPublishAlias` is set (upstream passes the `LambdaAlias` object).
#[derive(Debug, Clone)]
pub struct FunctionTarget {
    pub logical_id: String,
    /// `get_runtime_attr("name")`; an alias has none.
    pub name: Option<Value>,
    /// `get_runtime_attr("arn")`.
    pub arn: Value,
    /// `resource_attributes` of the target.
    pub attributes: Map<String, Value>,
}

impl FunctionTarget {
    /// `name`, else `arn` (`_construct_permission`).
    pub fn name_or_arn(&self) -> Value {
        self.name.clone().unwrap_or_else(|| self.arn.clone())
    }
    pub fn passthrough_attributes(&self) -> Map<String, Value> {
        model::passthrough(&self.attributes)
    }
}

/// `to_cloudformation(**kwargs)` arguments besides the event itself.
pub struct EventCtx<'a> {
    pub function: &'a FunctionTarget,
    /// The function's execution role (added to the output only when `Role` is unset).
    pub role: &'a mut CfnResource,
    /// `resources_to_link` result.
    pub linked: Map<String, Value>,
}

/// `resources_to_link`: what the event needs from `sam_template["Resources"]`.
pub type LinkFn = fn(&Parsed, &Ctx<'_>) -> TResult<Map<String, Value>>;

pub struct EventKind {
    pub event_type: &'static str,
    pub properties: &'static [PropSpec],
    /// `resources_to_link(sam_template["Resources"])`.
    pub link: Option<LinkFn>,
    pub translate: fn(&mut Parsed, &mut EventCtx<'_>, &mut Ctx<'_>) -> TResult<Vec<CfnResource>>,
}

pub static REGISTRY: &[&EventKind] = &[
    &push::SCHEDULE,
    &push::CLOUD_WATCH_EVENT,
    &push::EVENT_BRIDGE_RULE,
    &push::S3,
    &push::SNS,
    &push::ALEXA_SKILL,
    &push::IOT_RULE,
    &push::COGNITO,
    &pull::KINESIS,
    &pull::DYNAMODB,
    &pull::SQS,
    &pull::MSK,
    &pull::MQ,
    &pull::SELF_MANAGED_KAFKA,
    &pull::DOCUMENTDB,
    &cloudwatchlogs::KIND,
    &scheduler::KIND,
    &crate::resources::api_event::KIND,
    &crate::resources::http_api_event::KIND,
];

/// `event_resolver.resolve_resource_type(event_dict).from_dict(function_id + event_id,
/// event_dict, event_id)`. Type errors come back as `InvalidEventException(event_id)`.
pub fn from_dict(
    function_id: &str,
    event_id: &str,
    event: &Value,
) -> TResult<(&'static EventKind, Parsed)> {
    if !event.is_object() {
        // `resource_dict.get("Type")` on a non-dict raises AttributeError upstream.
        return Err(Cause::invalid_event(
            Some(event_id),
            &format!(
                "'{}' object has no attribute 'get'",
                crate::pyrepr::type_name(event)
            ),
        )
        .into());
    }
    let ty = event.get("Type");
    let kind = ty
        .and_then(Value::as_str)
        .and_then(|t| REGISTRY.iter().copied().find(|k| k.event_type == t));
    let Some(kind) = kind else {
        if matches!(ty.and_then(Value::as_str), Some("Api" | "HttpApi")) {
            return Err(Error::NotImplemented("Api/HttpApi function events".into()));
        }
        let shown = ty.map(crate::pyrepr::str_).unwrap_or_else(|| "None".into());
        return Err(Cause::invalid_event(
            Some(event_id),
            &format!(
                "Resource dict has missing or invalid value for key Type. Event Type is: {shown}."
            ),
        )
        .into());
    };
    if kind.properties.is_empty() {
        return Err(Error::NotImplemented(format!(
            "event type {}",
            kind.event_type
        )));
    }
    let logical_id = format!("{function_id}{event_id}");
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

impl Parsed {
    /// `self.relative_id` of an event source.
    pub fn event_id(&self) -> &str {
        self.relative_id.as_deref().unwrap_or(&self.logical_id)
    }
}

/// `PushEventSource._construct_permission`.
#[allow(clippy::too_many_arguments)] // mirrors upstream's keyword arguments
pub fn construct_permission(
    ev: &Parsed,
    function: &FunctionTarget,
    principal: &str,
    source_arn: Option<Value>,
    source_account: Option<Value>,
    suffix: &str,
    event_source_token: Option<Value>,
    prefix: Option<&str>,
) -> CfnResource {
    let prefix = prefix.unwrap_or(&ev.logical_id);
    let id = if !suffix.is_empty() && suffix.chars().all(|c| c.is_alphanumeric()) {
        format!("{prefix}Permission{suffix}")
    } else if suffix.is_empty() {
        // "".isalnum() is False: LogicalIdGenerator(prefix + "Permission", "").gen()
        format!("{prefix}Permission")
    } else {
        sam_template::logical_id::LogicalIdGenerator::new(
            format!("{prefix}Permission"),
            Some(&Value::from(suffix)),
            None,
        )
        .gen()
    };
    let mut p = CfnResource::with_attributes(
        id,
        "AWS::Lambda::Permission",
        &function.passthrough_attributes(),
    );
    p.set("Action", Value::from("lambda:InvokeFunction"));
    p.set("FunctionName", function.name_or_arn());
    p.set("Principal", Value::from(principal));
    p.set("SourceArn", source_arn);
    p.set("SourceAccount", source_account);
    p.set("EventSourceToken", event_source_token);
    p
}
