//! The `HttpApi` Function event source (upstream `model/eventsources/push.py::HttpApi`).
//!
//! Not ported yet: an empty property table makes `from_dict` report NotImplemented.

use crate::error::{Error, TResult};
use crate::eventsources::{EventCtx, EventKind};
use crate::model::{CfnResource, Parsed};
use crate::translator::Ctx;

fn translate(_: &mut Parsed, _: &mut EventCtx<'_>, _: &mut Ctx<'_>) -> TResult<Vec<CfnResource>> {
    Err(Error::NotImplemented("event type HttpApi".into()))
}

pub static KIND: EventKind = EventKind {
    event_type: "HttpApi",
    properties: &[],
    link: None,
    translate,
};
