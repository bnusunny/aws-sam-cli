//! The m2 fake's `kinesis` service (awsJson 1.1, `Kinesis_20131202.*`): `PutRecord`, as
//! `sam remote invoke` puts a record on a stream.
//!
//! State (case.json `seed.kinesis`): `{"streams": {"<name>": {}}}`. Records are appended
//! to `streams.<name>.records` (`{"Data": <base64 as sent>, "PartitionKey": ...}`).

use super::*;

pub(super) fn handle(req: &Request, state: &mut Value) -> Response {
    let body = body_json(req);
    match target_op(req).as_str() {
        "PutRecord" => {
            let name = body["StreamName"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| {
                    body["StreamARN"]
                        .as_str()
                        .and_then(|a| a.rsplit('/').next())
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            let Some(s) = state["streams"].get_mut(&name) else {
                return aws_json_err(
                    400,
                    "ResourceNotFoundException",
                    &format!("Stream {name} under account {ACCOUNT} not found."),
                );
            };
            if !s["records"].is_array() {
                s["records"] = json!([]);
            }
            let records = s["records"].as_array_mut().unwrap();
            records.push(json!({"Data": body["Data"], "PartitionKey": body["PartitionKey"]}));
            let seq = format!(
                "49650000000000000000000000000000000000000000000000{:06}",
                records.len()
            );
            json_ok(
                200,
                &json!({"ShardId": "shardId-000000000000", "SequenceNumber": seq}),
            )
        }
        _ => rest_json_err(
            400,
            "UnknownOperationException",
            &format!(
                "m2 fake: unsupported kinesis request {} {}",
                req.method, req.path
            ),
        ),
    }
}
