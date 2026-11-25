//! The m2 fake's `sqs` service (awsJson 1.0, `AmazonSQS.*`): `GetQueueUrl` and
//! `SendMessage`, as `sam remote invoke` sends a message to a queue.
//!
//! State (case.json `seed.sqs`): `{"queues": {"<queue url>": {}}}`. Sent messages are
//! appended to `queues.<url>.messages` (`{"MessageBody": ..., "MessageId": ...}` plus the
//! optional members as sent).

use super::*;

pub(super) fn handle(req: &Request, state: &mut Value) -> Response {
    let body = body_json(req);
    let missing = || {
        aws_json_err(
            400,
            "AWS.SimpleQueueService.NonExistentQueue",
            "The specified queue does not exist.",
        )
    };
    match target_op(req).as_str() {
        "GetQueueUrl" => {
            let name = body["QueueName"].as_str().unwrap_or("");
            let url = state["queues"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(u, _)| u.clone())
                .find(|u| u.rsplit('/').next() == Some(name));
            match url {
                Some(u) => json_ok(200, &json!({"QueueUrl": u})),
                None => missing(),
            }
        }
        "SendMessage" => {
            let url = body["QueueUrl"].as_str().unwrap_or("").to_owned();
            let Some(q) = state["queues"].get_mut(&url) else {
                return missing();
            };
            let text = body["MessageBody"].as_str().unwrap_or("").to_owned();
            let n = q["messages"].as_array().map(Vec::len).unwrap_or(0);
            let id = format!("00000000-0000-0000-0000-{:012}", n + 1);
            let mut msg = body.clone();
            if let Some(m) = msg.as_object_mut() {
                m.remove("QueueUrl");
                m.insert("MessageId".into(), json!(id));
            }
            if !q["messages"].is_array() {
                q["messages"] = json!([]);
            }
            q["messages"].as_array_mut().unwrap().push(msg);
            let mut out = json!({"MD5OfMessageBody": md5_hex(text.as_bytes()), "MessageId": id});
            if body.get("MessageGroupId").is_some() {
                out["SequenceNumber"] = json!(format!("{:020}", n + 1));
            }
            json_ok(200, &out)
        }
        _ => rest_json_err(
            400,
            "UnknownOperationException",
            &format!(
                "m2 fake: unsupported sqs request {} {}",
                req.method, req.path
            ),
        ),
    }
}
