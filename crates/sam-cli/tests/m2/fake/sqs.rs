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
            for (member, md5) in [
                ("MessageAttributes", "MD5OfMessageAttributes"),
                ("MessageSystemAttributes", "MD5OfMessageSystemAttributes"),
            ] {
                if let Some(a) = body[member].as_object() {
                    out[md5] = json!(md5_hex(&attributes_digest_input(a)));
                }
            }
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

/// SQS's message-attribute MD5 input: per attribute, sorted by name, the length-prefixed
/// (4-byte big-endian) name and data type, a transport byte (1 string, 2 binary) and the
/// length-prefixed value.
fn attributes_digest_input(a: &serde_json::Map<String, Value>) -> Vec<u8> {
    let mut names: Vec<&String> = a.keys().collect();
    names.sort();
    let mut out = Vec::new();
    let put = |out: &mut Vec<u8>, b: &[u8]| {
        out.extend_from_slice(&(b.len() as u32).to_be_bytes());
        out.extend_from_slice(b);
    };
    for n in names {
        let v = &a[n];
        put(&mut out, n.as_bytes());
        put(&mut out, v["DataType"].as_str().unwrap_or("").as_bytes());
        if let Some(s) = v["StringValue"].as_str() {
            out.push(1);
            put(&mut out, s.as_bytes());
        } else if let Some(b) = v["BinaryValue"].as_str() {
            // shortcut: digests the base64 text, not the decoded bytes (no decoder in
            // the fake); both sides send the same text, so the MD5 still compares.
            out.push(2);
            put(&mut out, b.as_bytes());
        }
    }
    out
}
