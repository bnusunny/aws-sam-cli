//! The output shapes of `GetDurableExecution`, `GetDurableExecutionHistory` and
//! `StopDurableExecution` (botocore `lambda/2015-03-31/service-2.json`), and botocore's
//! REST-JSON response parse over them: members in model order, unmodeled keys and `null`s
//! dropped, integers `int()`, booleans `ensure_boolean`, timestamps as `str(datetime)`
//! (see [`super::pytime`]). The formatters and `--format json` print this tree.

use serde_json::{Map, Value};

use super::pytime;

enum Shape {
    Str,
    Int,
    Bool,
    Ts,
    List(&'static str),
    Struct(&'static [(&'static str, &'static str)]),
}

const EVENT_ERROR: &[(&str, &str)] = &[("Error", "EventError")];
const EVENT_RESULT: &[(&str, &str)] = &[("Result", "EventResult")];

fn shape(name: &str) -> Shape {
    use Shape::*;
    match name {
        "GetDurableExecutionResponse" => Struct(&[
            ("DurableExecutionArn", "S"),
            ("DurableExecutionName", "S"),
            ("FunctionArn", "S"),
            ("InputPayload", "S"),
            ("Result", "S"),
            ("Error", "ErrorObject"),
            ("StartTimestamp", "T"),
            ("Status", "S"),
            ("EndTimestamp", "T"),
            ("Version", "S"),
            ("TraceHeader", "TraceHeader"),
            ("ExecutionDataIncluded", "B"),
            ("DurableConfig", "DurableConfig"),
        ]),
        "ErrorObject" => Struct(&[
            ("ErrorMessage", "S"),
            ("ErrorType", "S"),
            ("ErrorData", "S"),
            ("StackTrace", "StackTraceEntries"),
        ]),
        "StackTraceEntries" => List("S"),
        "TraceHeader" => Struct(&[("XAmznTraceId", "S")]),
        "DurableConfig" => Struct(&[
            ("KMSKeyArn", "S"),
            ("RetentionPeriodInDays", "I"),
            ("ExecutionTimeout", "I"),
        ]),
        "GetDurableExecutionHistoryResponse" => {
            Struct(&[("Events", "Events"), ("NextMarker", "S")])
        }
        "StopDurableExecutionResponse" => Struct(&[("StopTimestamp", "T")]),
        "Events" => List("Event"),
        "Event" => Struct(&[
            ("EventType", "S"),
            ("SubType", "S"),
            ("EventId", "I"),
            ("Id", "S"),
            ("Name", "S"),
            ("EventTimestamp", "T"),
            ("ParentId", "S"),
            ("ExecutionStartedDetails", "ExecutionStartedDetails"),
            ("ExecutionSucceededDetails", "ResultDetails"),
            ("ExecutionFailedDetails", "ErrorDetails"),
            ("ExecutionTimedOutDetails", "ErrorDetails"),
            ("ExecutionStoppedDetails", "ErrorDetails"),
            ("ContextStartedDetails", "Empty"),
            ("ContextSucceededDetails", "ResultDetails"),
            ("ContextFailedDetails", "ErrorDetails"),
            ("WaitStartedDetails", "WaitStartedDetails"),
            ("WaitSucceededDetails", "WaitSucceededDetails"),
            ("WaitCancelledDetails", "ErrorDetails"),
            ("StepStartedDetails", "Empty"),
            ("StepSucceededDetails", "StepSucceededDetails"),
            ("StepFailedDetails", "StepFailedDetails"),
            ("ChainedInvokeStartedDetails", "ChainedInvokeStartedDetails"),
            ("ChainedInvokeSucceededDetails", "ResultDetails"),
            ("ChainedInvokeFailedDetails", "ErrorDetails"),
            ("ChainedInvokeTimedOutDetails", "ErrorDetails"),
            ("ChainedInvokeStoppedDetails", "ErrorDetails"),
            ("CallbackStartedDetails", "CallbackStartedDetails"),
            ("CallbackSucceededDetails", "ResultDetails"),
            ("CallbackFailedDetails", "ErrorDetails"),
            ("CallbackTimedOutDetails", "ErrorDetails"),
            ("InvocationCompletedDetails", "InvocationCompletedDetails"),
        ]),
        "ExecutionStartedDetails" => Struct(&[("Input", "EventInput"), ("ExecutionTimeout", "I")]),
        "EventInput" => Struct(&[("Payload", "S"), ("Truncated", "B")]),
        "EventResult" => Struct(&[("Payload", "S"), ("Truncated", "B")]),
        "EventError" => Struct(&[("Payload", "ErrorObject"), ("Truncated", "B")]),
        "ResultDetails" => Struct(EVENT_RESULT),
        "ErrorDetails" => Struct(EVENT_ERROR),
        "Empty" => Struct(&[]),
        "WaitStartedDetails" => Struct(&[("Duration", "I"), ("ScheduledEndTimestamp", "T")]),
        "WaitSucceededDetails" => Struct(&[("Duration", "I")]),
        "StepSucceededDetails" => {
            Struct(&[("Result", "EventResult"), ("RetryDetails", "RetryDetails")])
        }
        "StepFailedDetails" => Struct(&[("Error", "EventError"), ("RetryDetails", "RetryDetails")]),
        "RetryDetails" => Struct(&[("CurrentAttempt", "I"), ("NextAttemptDelaySeconds", "I")]),
        "ChainedInvokeStartedDetails" => Struct(&[
            ("FunctionName", "S"),
            ("TenantId", "S"),
            ("Input", "EventInput"),
            ("ExecutedVersion", "S"),
            ("DurableExecutionArn", "S"),
        ]),
        "CallbackStartedDetails" => Struct(&[
            ("CallbackId", "S"),
            ("HeartbeatTimeout", "I"),
            ("Timeout", "I"),
        ]),
        "InvocationCompletedDetails" => Struct(&[
            ("StartTimestamp", "T"),
            ("EndTimestamp", "T"),
            ("RequestId", "S"),
            ("Error", "EventError"),
        ]),
        "I" => Int,
        "B" => Bool,
        "T" => Ts,
        _ => Str,
    }
}

/// botocore's parse of a response body `v` as output shape `name`.
pub fn parse(name: &str, v: &Value) -> Value {
    match shape(name) {
        Shape::Str => v.clone(),
        Shape::Int => match v {
            Value::Number(n) => n
                .as_i64()
                .map(Value::from)
                .or_else(|| n.as_f64().map(|f| Value::from(f.trunc() as i64)))
                .unwrap_or_else(|| v.clone()),
            Value::String(s) => s
                .trim()
                .parse::<i64>()
                .map(Value::from)
                .unwrap_or(v.clone()),
            other => other.clone(),
        },
        Shape::Bool => match v {
            Value::Bool(_) => v.clone(),
            Value::String(s) => Value::Bool(s.eq_ignore_ascii_case("true")),
            other => other.clone(),
        },
        Shape::Ts => pytime::parse_timestamp(v).map_or_else(|| v.clone(), Value::String),
        Shape::List(member) => match v {
            Value::Array(items) => Value::Array(items.iter().map(|i| parse(member, i)).collect()),
            other => other.clone(),
        },
        Shape::Struct(members) => {
            let Value::Object(obj) = v else {
                return Value::Object(Map::new());
            };
            let mut out = Map::new();
            for (m, s) in members {
                match obj.get(*m) {
                    None | Some(Value::Null) => {}
                    Some(raw) => {
                        out.insert((*m).to_owned(), parse(s, raw));
                    }
                }
            }
            Value::Object(out)
        }
    }
}

/// A [`parse`]d tree of shape `name` with its timestamps as `datetime.timestamp()` floats
/// (start-lambda's `DateTimeEncoder`).
pub fn timestamps_as_epoch(name: &str, v: &Value) -> Value {
    match (shape(name), v) {
        (Shape::Ts, Value::String(s)) => pytime::parse_str(s)
            .and_then(|(us, _)| serde_json::Number::from_f64(us as f64 / 1e6))
            .map_or_else(|| v.clone(), Value::Number),
        (Shape::List(member), Value::Array(items)) => Value::Array(
            items
                .iter()
                .map(|i| timestamps_as_epoch(member, i))
                .collect(),
        ),
        (Shape::Struct(members), Value::Object(obj)) => Value::Object(
            obj.iter()
                .map(|(k, x)| {
                    let s = members
                        .iter()
                        .find(|(m, _)| m == k)
                        .map_or("S", |(_, s)| *s);
                    (k.clone(), timestamps_as_epoch(s, x))
                })
                .collect(),
        ),
        _ => v.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn timestamps_become_epoch_floats() {
        let p = parse(
            "StopDurableExecutionResponse",
            &json!({"StopTimestamp": 1767225600.25}),
        );
        let e = timestamps_as_epoch("StopDurableExecutionResponse", &p);
        assert_eq!(e, json!({"StopTimestamp": 1767225600.25}));
    }

    #[test]
    fn model_order_and_types() {
        let raw = json!({
            "Status": "FAILED", "Extra": 1, "Error": {"StackTrace": ["a"], "ErrorType": "T"},
            "DurableExecutionArn": "arn", "StartTimestamp": 0, "Result": null,
            "ExecutionDataIncluded": "true", "DurableConfig": {"ExecutionTimeout": 3.9}
        });
        let p = parse("GetDurableExecutionResponse", &raw);
        let keys: Vec<&String> = p.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "DurableExecutionArn",
                "Error",
                "StartTimestamp",
                "Status",
                "ExecutionDataIncluded",
                "DurableConfig"
            ]
        );
        assert_eq!(p["Error"], json!({"ErrorType": "T", "StackTrace": ["a"]}));
        assert_eq!(p["ExecutionDataIncluded"], json!(true));
        assert_eq!(p["DurableConfig"]["ExecutionTimeout"], json!(3));
        assert!(p["StartTimestamp"].is_string());
    }
}
