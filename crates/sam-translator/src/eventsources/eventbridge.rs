//! EventBridge rule helpers (upstream `model/eventbridge_utils.py`,
//! `EventBridgeRuleUtils`) shared by the `Schedule`, `CloudWatchEvent`,
//! `EventBridgeRule` and `ScheduleV2` event sources, plus the SQS queue policies of
//! `model/sqs.py` they use.

use serde_json::{json, Map, Value};

use crate::error::{Cause, TResult};
use crate::model::{self, CfnResource};

/// `SQSQueuePolicies.sns_topic_send_message_role_policy`.
pub fn sns_topic_send_message_role_policy(topic_arn: &Value, queue_arn: &Value) -> Value {
    json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Action": "sqs:SendMessage",
            "Effect": "Allow",
            "Principal": "*",
            "Resource": queue_arn,
            "Condition": {"ArnEquals": {"aws:SourceArn": topic_arn}},
        }],
    })
}

/// `SQSQueuePolicies.eventbridge_dlq_send_message_resource_based_policy`.
pub fn eventbridge_dlq_send_message_resource_based_policy(
    rule_arn: &Value,
    queue_arn: &Value,
) -> Value {
    json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Action": "sqs:SendMessage",
            "Effect": "Allow",
            "Principal": {"Service": "events.amazonaws.com"},
            "Resource": queue_arn,
            "Condition": {"ArnEquals": {"aws:SourceArn": rule_arn}},
        }],
    })
}

/// `SQSQueuePolicy(logical_id, attributes)` with its two properties.
pub fn sqs_queue_policy(
    logical_id: &str,
    document: Value,
    queue_url: Value,
    attributes: &Map<String, Value>,
) -> TResult<CfnResource> {
    model::validate_logical_id(logical_id)?;
    let mut policy = CfnResource::with_attributes(logical_id, "AWS::SQS::QueuePolicy", attributes);
    policy.set("PolicyDocument", document);
    policy.set("Queues", json!([queue_url]));
    Ok(policy)
}

/// `create_dead_letter_queue_with_policy`: the queue and its policy.
pub fn create_dead_letter_queue_with_policy(
    rule_logical_id: &str,
    rule_arn: &Value,
    queue_logical_id: Option<&str>,
    attributes: &Map<String, Value>,
) -> TResult<Vec<CfnResource>> {
    let queue_id = match queue_logical_id.filter(|q| !q.is_empty()) {
        Some(q) => q.to_owned(),
        None => format!("{rule_logical_id}Queue"),
    };
    model::validate_logical_id(&queue_id)?;
    let queue = CfnResource::with_attributes(queue_id, "AWS::SQS::Queue", attributes);
    let dlq_arn = queue.get_att("Arn");
    let dlq_url = queue.ref_();
    let policy = sqs_queue_policy(
        &format!("{rule_logical_id}QueuePolicy"),
        eventbridge_dlq_send_message_resource_based_policy(rule_arn, &dlq_arn),
        dlq_url,
        attributes,
    )?;
    Ok(vec![queue, policy])
}

/// `validate_dlq_config`. Errors are reported against `source_logical_id` (upstream
/// passes the event's logical id, not its relative id).
pub fn validate_dlq_config(source_logical_id: &str, dead_letter_config: &Value) -> TResult<()> {
    let has = |k: &str| dead_letter_config.get(k).is_some();
    let (is_arn_defined, is_type_defined) = (has("Arn"), has("Type"));
    let fail = |m: &str| Err(Cause::invalid_event(Some(source_logical_id), m).into());
    if is_arn_defined && is_type_defined {
        return fail("You can either define 'Arn' or 'Type' property of DeadLetterConfig.");
    }
    if is_type_defined && dead_letter_config.get("Type").and_then(Value::as_str) != Some("SQS") {
        return fail("The only valid value for 'Type' property of DeadLetterConfig is 'SQS'.");
    }
    if !is_arn_defined && !is_type_defined {
        return fail("No 'Arn' or 'Type' property provided for DeadLetterConfig.");
    }
    Ok(())
}

/// `get_dlq_queue_arn_and_resources(cw_event_source, source_arn, attributes)`:
/// `logical_id` and `dead_letter_config` are the event source's.
pub fn get_dlq_queue_arn_and_resources(
    logical_id: &str,
    dead_letter_config: &Value,
    source_arn: &Value,
    attributes: &Map<String, Value>,
) -> TResult<(Value, Vec<CfnResource>)> {
    if let Some(arn) = dead_letter_config.get("Arn").filter(|a| !a.is_null()) {
        return Ok((arn.clone(), vec![]));
    }
    let queue_logical_id = match dead_letter_config.get("QueueLogicalId") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => {
            return Err(
                Cause::invalid_event(Some(logical_id), "QueueLogicalId must be a string").into(),
            )
        }
    };
    let resources =
        create_dead_letter_queue_with_policy(logical_id, source_arn, queue_logical_id, attributes)?;
    let arn = resources[0].get_att("Arn");
    Ok((arn, resources))
}

/// `generate_valid_target_id` (`model/events.py`): EventBridge target ids are at most
/// 64 characters.
pub fn generate_valid_target_id(logical_id: &str, suffix: &str) -> String {
    const MAX: usize = 64;
    let (l, s) = (logical_id.chars().count(), suffix.chars().count());
    if l + s <= MAX {
        return format!("{logical_id}{suffix}");
    }
    let keep: String = logical_id.chars().take(MAX.saturating_sub(s)).collect();
    format!("{keep}{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_id_truncates() {
        assert_eq!(
            generate_valid_target_id("Fn", "LambdaTarget"),
            "FnLambdaTarget"
        );
        let long = "A".repeat(60);
        let id = generate_valid_target_id(&long, "LambdaTarget");
        assert_eq!(id.len(), 64);
        assert!(id.ends_with("LambdaTarget"));
    }

    #[test]
    fn dlq_config_validation() {
        assert!(validate_dlq_config("E", &json!({"Type": "SQS"})).is_ok());
        assert!(validate_dlq_config("E", &json!({"Arn": "a"})).is_ok());
        assert!(validate_dlq_config("E", &json!({})).is_err());
        assert!(validate_dlq_config("E", &json!({"Type": "SNS"})).is_err());
        assert!(validate_dlq_config("E", &json!({"Type": "SQS", "Arn": "a"})).is_err());
    }
}
