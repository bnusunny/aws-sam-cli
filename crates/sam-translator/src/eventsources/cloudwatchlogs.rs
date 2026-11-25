//! `CloudWatchLogs` event source (upstream `model/eventsources/cloudwatchlogs.py`).

use crate::error::{Error, TResult};
use crate::eventsources::{EventCtx, EventKind};
use crate::model::{CfnResource, Parsed};
use crate::translator::Ctx;

fn todo(p: &mut Parsed, _: &mut EventCtx<'_>, _: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    Err(Error::NotImplemented(format!(
        "event type {}",
        p.resource_type
    )))
}

pub static KIND: EventKind = EventKind {
    event_type: "CloudWatchLogs",
    properties: &[],
    link: None,
    translate: todo,
};
