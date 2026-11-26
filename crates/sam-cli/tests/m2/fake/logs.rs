//! The m2 fake's `logs` service (awsJson 1.1, `X-Amz-Target: Logs_20140328.<Op>`).
//!
//! State (case.json `seed.logs`): `{"groups": {"<log group>": [<FilteredLogEvent>, ...]}}`,
//! each event written in the model's member order (`logStreamName`, `timestamp`, `message`,
//! `ingestionTime`, `eventId`); they are returned as given.
//!
//! - `FilterLogEvents`: the group's events with `startTime <= timestamp <= endTime` that
//!   match `filterPattern` (every term, or the quoted phrase, as a substring); one page,
//!   or pages of `seed.logs.page_size` events (`nextToken`).
//!   An unknown group is `ResourceNotFoundException`; `startTime > endTime` is
//!   `InvalidParameterException`.
//! - `DescribeLogStreams`: the group's distinct stream names (`limit` honoured).

use super::*;

fn not_found() -> Response {
    aws_json_err(
        400,
        "ResourceNotFoundException",
        "The specified log group does not exist.",
    )
}

/// CloudWatch's filter pattern, reduced to what the cases use: a quoted phrase, or
/// whitespace-separated terms that must all appear.
fn matches(pattern: &str, message: &str) -> bool {
    let p = pattern.trim();
    if p.len() >= 2 && p.starts_with('"') && p.ends_with('"') {
        return message.contains(&p[1..p.len() - 1]);
    }
    p.split_whitespace()
        .all(|t| message.contains(t.trim_matches('"')))
}

pub(super) fn handle(req: &Request, state: &mut Value) -> Response {
    let body = body_json(req);
    let group = body["logGroupName"].as_str().unwrap_or("");
    let events = state["groups"].get(group).cloned();
    match target_op(req).as_str() {
        "FilterLogEvents" => {
            let Some(events) = events else {
                return not_found();
            };
            let start = body["startTime"].as_i64();
            let end = body["endTime"].as_i64();
            if let (Some(s), Some(e)) = (start, end) {
                if s > e {
                    return aws_json_err(
                        400,
                        "InvalidParameterException",
                        "endTime must be greater than or equal to startTime",
                    );
                }
            }
            let pattern = body["filterPattern"].as_str();
            let out: Vec<Value> = events
                .as_array()
                .into_iter()
                .flatten()
                .filter(|e| {
                    let ts = e["timestamp"].as_i64().unwrap_or(0);
                    start.is_none_or(|s| ts >= s)
                        && end.is_none_or(|x| ts <= x)
                        && pattern.is_none_or(|p| matches(p, e["message"].as_str().unwrap_or("")))
                })
                .cloned()
                .collect();
            // `seed.logs.page_size`: pages of that many events, `nextToken` = next index.
            let size = state["page_size"]
                .as_u64()
                .map_or(out.len().max(1), |n| n as usize);
            let from = body["nextToken"]
                .as_str()
                .and_then(|t| t.parse::<usize>().ok())
                .unwrap_or(0)
                .min(out.len());
            let to = (from + size).min(out.len());
            let mut resp = json!({"events": out[from..to], "searchedLogStreams": []});
            if to < out.len() {
                resp["nextToken"] = json!(to.to_string());
            }
            json_ok(200, &resp)
        }
        "DescribeLogStreams" => {
            let Some(events) = events else {
                return not_found();
            };
            let limit = body["limit"].as_u64().unwrap_or(50) as usize;
            let mut names: Vec<String> = Vec::new();
            for e in events.as_array().into_iter().flatten() {
                let n = e["logStreamName"].as_str().unwrap_or("").to_owned();
                if !names.contains(&n) {
                    names.push(n);
                }
            }
            let streams: Vec<Value> = names
                .into_iter()
                .take(limit)
                .map(|n| json!({"logStreamName": n}))
                .collect();
            json_ok(200, &json!({"logStreams": streams}))
        }
        other => aws_json_err(
            400,
            "UnknownOperationException",
            &format!("m2 fake: unsupported logs operation {other}"),
        ),
    }
}
