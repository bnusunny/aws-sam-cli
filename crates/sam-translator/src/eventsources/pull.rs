//! Pull (event source mapping) event sources (upstream `model/eventsources/pull.py`):
//! Kinesis, DynamoDB, SQS, MSK, MQ, SelfManagedKafka, DocumentDB.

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

macro_rules! stub {
    ($name:ident, $t:literal) => {
        pub static $name: EventKind = EventKind {
            event_type: $t,
            properties: &[],
            link: None,
            translate: todo,
        };
    };
}
stub!(KINESIS, "Kinesis");
stub!(DYNAMODB, "DynamoDB");
stub!(SQS, "SQS");
stub!(MSK, "MSK");
stub!(MQ, "MQ");
stub!(SELF_MANAGED_KAFKA, "SelfManagedKafka");
stub!(DOCUMENTDB, "DocumentDB");
