//! Push event sources (upstream `model/eventsources/push.py`): Schedule,
//! CloudWatchEvent, EventBridgeRule, S3, SNS, AlexaSkill, IoTRule, Cognito.
//! (Api and HttpApi are ported with the API generators.)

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
stub!(SCHEDULE, "Schedule");
stub!(CLOUD_WATCH_EVENT, "CloudWatchEvent");
stub!(EVENT_BRIDGE_RULE, "EventBridgeRule");
stub!(S3, "S3");
stub!(SNS, "SNS");
stub!(ALEXA_SKILL, "AlexaSkill");
stub!(IOT_RULE, "IoTRule");
stub!(COGNITO, "Cognito");
