//! `CloudWatchLogs` event source (upstream `model/eventsources/cloudwatchlogs.py`).

use serde_json::{json, Value};

use crate::error::TResult;
use crate::eventsources::{construct_permission, EventCtx, EventKind};
use crate::model::{prop, CfnResource, Parsed, V};
use crate::translator::Ctx;

pub static KIND: EventKind = EventKind {
    event_type: "CloudWatchLogs",
    properties: &[
        prop("LogGroupName", true, V::Str),
        prop("FilterPattern", true, V::Str),
    ],
    link: None,
    translate,
};

const PRINCIPAL: &str = "logs.amazonaws.com";

/// `CloudWatchLogs.to_cloudformation`.
fn translate(
    p: &mut Parsed,
    ectx: &mut EventCtx<'_>,
    ctx: &mut Ctx<'_>,
) -> TResult<Vec<CfnResource>> {
    let function = ectx.function;
    let source_arn = source_arn(p, ctx);
    let permission = construct_permission(
        p,
        function,
        PRINCIPAL,
        Some(source_arn),
        None,
        "",
        None,
        None,
    );
    let mut filter = CfnResource::with_attributes(
        &p.logical_id,
        "AWS::Logs::SubscriptionFilter",
        &function.passthrough_attributes(),
    );
    filter.depends_on = Some(json!([permission.logical_id]));
    filter.set("LogGroupName", p.get("LogGroupName").cloned());
    filter.set("FilterPattern", p.get("FilterPattern").cloned());
    filter.set("DestinationArn", function.arn.clone());
    Ok(vec![permission, filter])
}

/// `get_source_arn`.
fn source_arn(p: &Parsed, ctx: &Ctx<'_>) -> Value {
    let arn = format!(
        "arn:{}:logs:${{AWS::Region}}:${{AWS::AccountId}}:log-group:${{__LogGroupName__}}:*",
        ctx.partition
    );
    json!({"Fn::Sub": [arn, {"__LogGroupName__": p.get("LogGroupName")}]})
}
