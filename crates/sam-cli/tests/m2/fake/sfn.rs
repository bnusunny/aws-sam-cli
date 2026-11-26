//! The m2 fake's `states` service (Step Functions, awsJson 1.0): `StartExecution` and
//! `DescribeExecution`, as `sam remote invoke` polls a state machine execution.
//!
//! State (case.json `seed.states`):
//! `{"stateMachines": {"<arn>": {"status": "SUCCEEDED", "output": <value>, "error": "...",
//!   "cause": "...", "running_polls": 1}}}`. An execution reports `RUNNING` for the first
//! `running_polls` describes, then `status` (default `SUCCEEDED`). Without `output` (and
//! without `error`) a successful execution outputs its input. Executions are kept under
//! `executions.<arn>`.

use super::*;

const START: i64 = 1_714_979_289; // 2024-05-06T07:08:09Z
const STOP: i64 = START + 2;

pub(super) fn handle(req: &Request, state: &mut Value) -> Response {
    let body = body_json(req);
    match target_op(req).as_str() {
        // `sam sync`'s Step Functions flow (W6): the new definition is kept on the machine.
        "UpdateStateMachine" => {
            let sm = body["stateMachineArn"].as_str().unwrap_or("").to_owned();
            let Some(m) = state["stateMachines"].get_mut(&sm) else {
                return aws_json_err(
                    400,
                    "StateMachineDoesNotExist",
                    &format!("State Machine Does Not Exist: '{sm}'"),
                );
            };
            m["definition"] = body["definition"].clone();
            json_ok(200, &json!({"updateDate": START}))
        }
        // `seed.states.stateMachines.<arn>.loggingConfiguration`, for `sam logs`.
        "DescribeStateMachine" => {
            let sm = body["stateMachineArn"].as_str().unwrap_or("").to_owned();
            let Some(m) = state["stateMachines"].get(&sm) else {
                return aws_json_err(
                    400,
                    "StateMachineDoesNotExist",
                    &format!("State Machine Does Not Exist: '{sm}'"),
                );
            };
            let mut out = json!({
                "stateMachineArn": sm,
                "name": sm.rsplit(':').next().unwrap_or(""),
                "definition": "{}",
                "roleArn": format!("arn:aws:iam::{ACCOUNT}:role/m2"),
                "type": "STANDARD",
                "creationDate": START,
            });
            if let Some(l) = m.get("loggingConfiguration") {
                out["loggingConfiguration"] = l.clone();
            }
            json_ok(200, &out)
        }
        "StartExecution" => {
            let sm = body["stateMachineArn"].as_str().unwrap_or("").to_owned();
            if state["stateMachines"].get(&sm).is_none() {
                return aws_json_err(
                    400,
                    "StateMachineDoesNotExist",
                    &format!("State Machine Does Not Exist: '{sm}'"),
                );
            }
            let name = body["name"].as_str().unwrap_or("execution").to_owned();
            let sm_name = sm.rsplit(':').next().unwrap_or("").to_owned();
            let arn = format!("arn:aws:states:us-east-1:{ACCOUNT}:execution:{sm_name}:{name}");
            if !state["executions"].is_object() {
                state["executions"] = json!({});
            }
            state["executions"][arn.as_str()] = json!({
                "stateMachineArn": sm,
                "name": name,
                "input": body["input"],
                "polls": 0,
            });
            json_ok(200, &json!({"executionArn": arn, "startDate": START}))
        }
        "DescribeExecution" => {
            let arn = body["executionArn"].as_str().unwrap_or("").to_owned();
            let Some(ex) = state["executions"].get(&arn).cloned() else {
                return aws_json_err(
                    400,
                    "ExecutionDoesNotExist",
                    &format!("Execution Does Not Exist: '{arn}'"),
                );
            };
            let sm_arn = ex["stateMachineArn"].as_str().unwrap_or("").to_owned();
            let sm = state["stateMachines"][sm_arn.as_str()].clone();
            let polls = ex["polls"].as_u64().unwrap_or(0);
            state["executions"][arn.as_str()]["polls"] = json!(polls + 1);
            let mut out = json!({
                "executionArn": arn,
                "stateMachineArn": sm_arn,
                "name": ex["name"],
                "status": "RUNNING",
                "startDate": START,
                "input": ex["input"],
                "inputDetails": {"included": true},
            });
            if polls < sm["running_polls"].as_u64().unwrap_or(0) {
                return json_ok(200, &out);
            }
            let status = sm["status"].as_str().unwrap_or("SUCCEEDED");
            out["status"] = json!(status);
            out["stopDate"] = json!(STOP);
            if let Some(e) = sm["error"].as_str() {
                out["error"] = json!(e);
                out["cause"] = sm["cause"].clone();
            } else {
                out["output"] = match &sm["output"] {
                    Value::Null => ex["input"].clone(),
                    Value::String(s) => json!(s),
                    v => json!(v.to_string()),
                };
                out["outputDetails"] = json!({"included": true});
            }
            json_ok(200, &out)
        }
        _ => rest_json_err(
            400,
            "UnknownOperationException",
            &format!(
                "m2 fake: unsupported sfn request {} {}",
                req.method, req.path
            ),
        ),
    }
}
