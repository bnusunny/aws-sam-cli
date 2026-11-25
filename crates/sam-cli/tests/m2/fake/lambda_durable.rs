//! The m2 fake's Lambda durable-execution API (restJson, `/2025-12-01/...`), as botocore's
//! `lambda/2015-03-31/service-2.json` models it:
//!
//! - `POST /2025-12-01/durable-execution-callbacks/{CallbackId}/{succeed|fail|heartbeat}`
//! - `GET  /2025-12-01/durable-executions/{DurableExecutionArn}` (`GetDurableExecution`)
//! - `GET  /2025-12-01/durable-executions/{DurableExecutionArn}/history`
//! - `POST /2025-12-01/durable-executions/{DurableExecutionArn}/stop`
//!
//! State (case.json `seed.lambda`):
//! - `callbacks`: `{"<CallbackId>": {"Status": "STARTED" | "TIMED_OUT" | ...}}`. A known
//!   `STARTED` callback records the call (`Status`, `Result`, `Error`, `Heartbeats`); a
//!   `TIMED_OUT` one answers `CallbackTimeoutException`; an unknown id
//!   `ResourceNotFoundException`.
//! - `executions`: `{"<arn>": {"Execution": <GetDurableExecution response>,
//!   "History": <GetDurableExecutionHistory response>}}`, timestamps as epoch seconds (the
//!   restJson wire form). `stop` on a `RUNNING` execution sets `Status: STOPPED`,
//!   `EndTimestamp` and `Error`; on any other status it is `InvalidParameterValueException`.

use super::*;

/// `StopTimestamp` / `EndTimestamp` the fake stamps on a stopped execution (fixed, so both
/// sides see the same response).
const STOP_TIMESTAMP: i64 = 1_767_225_600;

/// The path's segments, each percent-decoded (ARN labels carry encoded `/` and `:`).
fn segments(path: &str) -> Vec<String> {
    path.trim_start_matches('/')
        .split('/')
        .map(url_decode)
        .collect()
}

pub(super) fn handle(req: &Request, state: &mut Value) -> Response {
    let seg = segments(&req.path);
    let seg: Vec<&str> = seg.iter().map(String::as_str).collect();
    match (req.method.as_str(), seg.as_slice()) {
        ("POST", ["2025-12-01", "durable-execution-callbacks", id, action]) => {
            callback(req, state, id, action)
        }
        ("GET", ["2025-12-01", "durable-executions", arn]) => match execution(state, arn) {
            Some(e) => json_ok(200, &e["Execution"]),
            None => not_found(arn),
        },
        ("GET", ["2025-12-01", "durable-executions", arn, "history"]) => {
            match execution(state, arn) {
                Some(e) => json_ok(200, &e["History"]),
                None => not_found(arn),
            }
        }
        ("POST", ["2025-12-01", "durable-executions", arn, "stop"]) => stop(req, state, arn),
        _ => rest_json_err(
            400,
            "UnknownOperationException",
            &format!(
                "m2 fake: unsupported lambda request {} {}",
                req.method, req.path
            ),
        ),
    }
}

fn not_found(arn: &str) -> Response {
    rest_json_err(
        404,
        "ResourceNotFoundException",
        &format!("Durable execution {arn} not found."),
    )
}

fn execution<'a>(state: &'a Value, arn: &str) -> Option<&'a Value> {
    state.get("executions").and_then(|e| e.get(arn))
}

fn callback(req: &Request, state: &mut Value, id: &str, action: &str) -> Response {
    let Some(cb) = state
        .get_mut("callbacks")
        .and_then(|c| c.get_mut(id))
        .filter(|c| c.is_object())
    else {
        return rest_json_err(
            404,
            "ResourceNotFoundException",
            &format!("Callback {id} not found."),
        );
    };
    match cb["Status"].as_str().unwrap_or("STARTED") {
        "STARTED" => {}
        "TIMED_OUT" => {
            return rest_json_err(
                400,
                "CallbackTimeoutException",
                &format!("Callback {id} has timed out."),
            )
        }
        other => {
            return rest_json_err(
                400,
                "InvalidParameterValueException",
                &format!("Callback {id} is already {other}."),
            )
        }
    }
    match action {
        "succeed" => {
            cb["Status"] = json!("SUCCEEDED");
            if !req.body.is_empty() {
                cb["Result"] = json!(String::from_utf8_lossy(&req.body));
            }
        }
        "fail" => {
            cb["Status"] = json!("FAILED");
            cb["Error"] = body_json(req);
        }
        "heartbeat" => {
            let n = cb["Heartbeats"].as_u64().unwrap_or(0);
            cb["Heartbeats"] = json!(n + 1);
        }
        _ => {
            return rest_json_err(
                400,
                "UnknownOperationException",
                &format!("m2 fake: unsupported callback action {action}"),
            )
        }
    }
    json_ok(200, &json!({}))
}

fn stop(req: &Request, state: &mut Value, arn: &str) -> Response {
    let Some(exec) = state
        .get_mut("executions")
        .and_then(|e| e.get_mut(arn))
        .and_then(|e| e.get_mut("Execution"))
    else {
        return not_found(arn);
    };
    let status = exec["Status"].as_str().unwrap_or("").to_owned();
    if status != "RUNNING" {
        return rest_json_err(
            400,
            "InvalidParameterValueException",
            &format!("Durable execution {arn} is not running (status {status})."),
        );
    }
    exec["Status"] = json!("STOPPED");
    exec["EndTimestamp"] = json!(STOP_TIMESTAMP);
    let error = body_json(req);
    if error != json!({}) {
        exec["Error"] = error;
    }
    json_ok(200, &json!({ "StopTimestamp": STOP_TIMESTAMP }))
}
