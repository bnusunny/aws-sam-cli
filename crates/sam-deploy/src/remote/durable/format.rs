//! `samcli/lib/utils/durable_formatters.py`, over the botocore-shaped dicts
//! [`super::DurableClient`] returns.

use serde_json::Value;

use sam_template::pyjson;

use super::ExecutionDetails;

const MAX_FIELD_LENGTH: usize = 100;
/// Shorter limit when both Payload and Error columns are present.
const MAX_FIELD_LENGTH_WITH_ERROR: usize = 60;
const TRUNCATION_SUFFIX: &str = "...";

/// `json.dumps(v, indent=2, default=str)`.
fn dumps_indent2(v: &Value) -> String {
    pyjson::dumps(v, &pyjson::DumpOptions::indented(2))
}

/// Python truthiness of a JSON value (`None`, `""`, `0`, `False`, `{}`, `[]` are false).
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// Python `str(v)` of a parsed value: strings as is, ints as ints, the rest as `repr`.
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

/// Python `repr` of a dict/list/str/bool/int/None.
fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if !n.is_i64() && !n.is_u64() => {
                pyjson::dumps(&Value::from(f), &Default::default())
            }
            _ => n.to_string(),
        },
        Value::String(s) => py_repr_str(s),
        Value::Array(a) => format!("[{}]", a.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(o) => format!(
            "{{{}}}",
            o.iter()
                .map(|(k, v)| format!("{}: {}", py_repr_str(k), py_repr(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Python `repr(str)`: single quotes unless the text has `'` and no `"`.
fn py_repr_str(s: &str) -> String {
    let q = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(q);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == q => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push(q);
    out
}

fn chars_len(s: &str) -> usize {
    s.chars().count()
}

/// `truncate_field`: compact JSON when the value parses, then cut to `max_length`.
pub fn truncate_field(value: &str, max_length: usize) -> (String, bool) {
    let compressed = match serde_json::from_str::<Value>(value) {
        Ok(parsed) => pyjson::dumps(
            &parsed,
            &pyjson::DumpOptions {
                separators: Some((",".into(), ":".into())),
                ..Default::default()
            },
        ),
        Err(_) => value.to_owned(),
    };
    if chars_len(&compressed) <= max_length {
        return (compressed, false);
    }
    let keep = max_length - TRUNCATION_SUFFIX.len();
    let head: String = compressed.chars().take(keep).collect();
    (format!("{head}{TRUNCATION_SUFFIX}"), true)
}

/// `format_timestamp`: `strftime("%H:%M:%S")` of the event's datetime (`str(datetime)`
/// in the dict).
fn format_timestamp(v: Option<&Value>) -> String {
    if !truthy(v) {
        return "-".into();
    }
    match v {
        Some(Value::String(s)) if s.len() >= 19 => s[11..19].to_owned(),
        Some(other) => py_str(other),
        None => "-".into(),
    }
}

/// `format_execution_history`.
pub fn format_execution_history(history: &Value, format: &str, execution_arn: &str) -> String {
    if format == "json" {
        dumps_indent2(history)
    } else {
        format_execution_history_table(history, execution_arn)
    }
}

/// `format_execution_details`.
pub fn format_execution_details(
    execution_arn: &str,
    details: &ExecutionDetails,
    format: &str,
) -> String {
    if format == "json" {
        dumps_indent2(&details.value)
    } else {
        format_execution_details_summary(execution_arn, details)
    }
}

fn get_str<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
    v.get(k)
}

/// `format_execution_details_summary`.
pub fn format_execution_details_summary(execution_arn: &str, details: &ExecutionDetails) -> String {
    let d = &details.value;
    let duration = match (details.start_micros, details.end_micros) {
        (Some(s), Some(e)) => format!("{:.2}s", (e - s) as f64 / 1e6),
        _ => "N/A".into(),
    };
    let status = d
        .get("Status")
        .map(py_str)
        .unwrap_or_else(|| "UNKNOWN".into());
    let status_display = match status.as_str() {
        "SUCCEEDED" => "SUCCEEDED ✅".to_owned(),
        "FAILED" => "FAILED ❌".to_owned(),
        "TIMED_OUT" | "STOPPED" => format!("{status} ⚠️"),
        _ => status.clone(),
    };
    let input = get_str(d, "InputPayload")
        .map(py_str)
        .unwrap_or_else(|| "N/A".into());
    let name = get_str(d, "DurableExecutionName")
        .map(py_str)
        .unwrap_or_else(|| "N/A".into());
    let mut summary = format!(
        "\nExecution Summary:\n=========================\nARN:      {execution_arn}\nName:     {name}\nDuration: {duration}\nStatus:   {status_display}\nInput:    {input}"
    );
    if let Some(r) = d.get("Result") {
        summary.push_str(&format!("\nResult:   {}", py_str(r)));
    }
    if let Some(e) = d.get("Error") {
        let msg = e
            .get("ErrorMessage")
            .map(py_str)
            .unwrap_or_else(|| "Unknown error".into());
        let ty = e
            .get("ErrorType")
            .map(py_str)
            .unwrap_or_else(|| "Unknown".into());
        summary.push_str(&format!("\nError:    {ty}: {msg}"));
    }
    summary
}

/// `event.get(key, {})`.
fn details<'a>(event: &'a Value, key: &str) -> &'a Value {
    static EMPTY: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    event
        .get(key)
        .unwrap_or_else(|| EMPTY.get_or_init(|| Value::Object(Default::default())))
}

fn event_type(event: &Value) -> &str {
    event.get("EventType").and_then(Value::as_str).unwrap_or("")
}

/// `format_event_details`.
pub fn format_event_details(event: &Value) -> String {
    let num = |d: &Value, k: &str| -> Option<String> {
        let v = d.get(k);
        truthy(v).then(|| py_str(v.unwrap_or(&Value::Null)))
    };
    match event_type(event) {
        "ExecutionStarted" => num(
            details(event, "ExecutionStartedDetails"),
            "ExecutionTimeout",
        )
        .map(|t| format!("Timeout: {t}s"))
        .unwrap_or_default(),
        "WaitStarted" => num(details(event, "WaitStartedDetails"), "Duration")
            .map(|t| format!("Duration: {t}s"))
            .unwrap_or_default(),
        "CallbackStarted" => {
            let d = details(event, "CallbackStartedDetails");
            let mut parts = Vec::new();
            if let Some(t) = num(d, "Timeout") {
                parts.push(format!("Timeout: {t}s"));
            }
            if let Some(h) = num(d, "HeartbeatTimeout") {
                parts.push(format!("Heartbeat: {h}s"));
            }
            parts.join(", ")
        }
        "StepSucceeded" => {
            let d = details(event, "StepSucceededDetails");
            let attempt = details(d, "RetryDetails").get("CurrentAttempt");
            match attempt.and_then(Value::as_i64) {
                Some(n) if n != 0 && n - 1 > 0 => format!("Retries Attempted: {}", n - 1),
                _ => String::new(),
            }
        }
        "InvocationCompleted" => num(details(event, "InvocationCompletedDetails"), "RequestId")
            .map(|r| format!("Invocation Id: {r}"))
            .unwrap_or_default(),
        "ExecutionTimedOut" => {
            let e = details(event, "ExecutionTimedOutDetails").get("Error");
            if truthy(e) {
                format!("Error: {}", py_str(e.unwrap_or(&Value::Null)))
            } else {
                "Execution exceeded timeout".into()
            }
        }
        _ => String::new(),
    }
}

/// `format_event_result`.
pub fn format_event_result(event: &Value, has_errors: bool) -> (String, bool) {
    let max = if has_errors {
        MAX_FIELD_LENGTH_WITH_ERROR
    } else {
        MAX_FIELD_LENGTH
    };
    let (details_key, data_key) = match event_type(event) {
        "ExecutionStarted" => ("ExecutionStartedDetails", "Input"),
        "StepSucceeded" => ("StepSucceededDetails", "Result"),
        "InvocationCompleted" => ("InvocationCompletedDetails", "Result"),
        "ExecutionSucceeded" => ("ExecutionSucceededDetails", "Result"),
        "CallbackSucceeded" => ("CallbackSucceededDetails", "Result"),
        "ChainedInvokeSucceeded" => ("ChainedInvokeSucceededDetails", "Result"),
        "ContextSucceeded" => ("ContextSucceededDetails", "Result"),
        _ => return ("-".into(), false),
    };
    let data = details(event, details_key).get(data_key);
    if truthy(data) {
        if let Some(Value::Object(o)) = data {
            return match o.get("Payload") {
                Some(p) => truncate_field(&py_str(p), max),
                None => ("-".into(), false),
            };
        }
        return truncate_field(&py_str(data.unwrap_or(&Value::Null)), max);
    }
    ("-".into(), false)
}

/// `_extract_error`.
fn extract_error(event: &Value) -> (Option<String>, bool) {
    let key = match event_type(event) {
        "ExecutionFailed" => "ExecutionFailedDetails",
        "ExecutionTimedOut" => "ExecutionTimedOutDetails",
        "ExecutionStopped" => "ExecutionStoppedDetails",
        "ContextFailed" => "ContextFailedDetails",
        "StepFailed" => "StepFailedDetails",
        "ChainedInvokeFailed" => "ChainedInvokeFailedDetails",
        "ChainedInvokeTimedOut" => "ChainedInvokeTimedOutDetails",
        "ChainedInvokeStopped" => "ChainedInvokeStoppedDetails",
        "CallbackFailed" => "CallbackFailedDetails",
        "CallbackTimedOut" => "CallbackTimedOutDetails",
        "InvocationCompleted" => "InvocationCompletedDetails",
        _ => return (None, false),
    };
    let Some(Value::Object(error)) = details(event, key).get("Error") else {
        return (None, false);
    };
    let Some(Value::Object(p)) = error.get("Payload") else {
        return (None, false);
    };
    let field = |k: &str| {
        p.get(k)
            .filter(|v| truthy(Some(v)))
            .map(py_str)
            .unwrap_or_default()
    };
    let (ty, msg) = (field("ErrorType"), field("ErrorMessage"));
    if !ty.is_empty() && !msg.is_empty() {
        let (s, t) = truncate_field(&format!("{ty}: {msg}"), MAX_FIELD_LENGTH_WITH_ERROR);
        return (Some(s), t);
    }
    let s = if ty.is_empty() { msg } else { ty };
    if s.is_empty() {
        return (None, false);
    }
    let (s, t) = truncate_field(&s, MAX_FIELD_LENGTH_WITH_ERROR);
    (Some(s), t)
}

/// `value or "-"` of an event field.
fn or_dash(v: Option<&Value>) -> String {
    if truthy(v) {
        py_str(v.unwrap_or(&Value::Null))
    } else {
        "-".into()
    }
}

/// `format_execution_history_table`.
pub fn format_execution_history_table(history: &Value, execution_arn: &str) -> String {
    let events: &[Value] = history
        .get("Events")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if events.is_empty() {
        return "No execution events found.".into();
    }
    let has_errors = events.iter().any(|e| extract_error(e).0.is_some());
    let mut any_truncated = false;
    let mut headers = vec![
        "Event Id",
        "Event Type",
        "SubType",
        "Name",
        "Timestamp",
        "Details",
        "Payload",
    ];
    if has_errors {
        headers.push("Error");
    }
    let mut rows: Vec<Vec<String>> = Vec::new();
    for event in events {
        let (payload, pt) = format_event_result(event, has_errors);
        any_truncated |= pt;
        let d = format_event_details(event);
        let mut row = vec![
            or_dash(event.get("EventId")),
            or_dash(event.get("EventType")),
            or_dash(event.get("SubType")),
            or_dash(event.get("Name")),
            format_timestamp(event.get("EventTimestamp")),
            if d.is_empty() { "-".into() } else { d },
            payload,
        ];
        if has_errors {
            let (err, et) = extract_error(event);
            any_truncated |= et;
            row.push(err.unwrap_or_else(|| "-".into()));
        }
        rows.push(row);
    }
    let mut table = create_table(&headers, &rows);
    if any_truncated {
        table.push_str(&format!(
            "\n\nNote: Some fields were truncated. Use 'sam local execution history {execution_arn} --format json' to view full output."
        ));
    }
    table
}

/// Python `str.center(width)`.
fn center(s: &str, width: usize) -> String {
    let len = chars_len(s);
    if len >= width {
        return s.to_owned();
    }
    let marg = width - len;
    let left = marg / 2 + (marg & width & 1);
    format!("{}{s}{}", " ".repeat(left), " ".repeat(marg - left))
}

fn ljust(s: &str, width: usize) -> String {
    let len = chars_len(s);
    format!("{s}{}", " ".repeat(width.saturating_sub(len)))
}

/// `_create_table`.
fn create_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let widths: Vec<usize> = headers
        .iter()
        .enumerate()
        .map(|(i, h)| {
            rows.iter()
                .map(|r| chars_len(&r[i]))
                .chain([chars_len(h)])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let rule = |l: &str, m: &str, r: &str| {
        format!(
            "{l}{}{r}",
            widths
                .iter()
                .map(|w| "─".repeat(w + 2))
                .collect::<Vec<_>>()
                .join(m)
        )
    };
    let mut lines = vec![
        rule("┌", "┬", "┐"),
        format!(
            "│ {} │",
            headers
                .iter()
                .zip(&widths)
                .map(|(h, w)| center(h, *w))
                .collect::<Vec<_>>()
                .join(" │ ")
        ),
        rule("├", "┼", "┤"),
    ];
    for row in rows {
        lines.push(format!(
            "│ {} │",
            headers
                .iter()
                .zip(&widths)
                .zip(row)
                .map(|((h, w), v)| {
                    if matches!(*h, "Details" | "Payload" | "Error") {
                        ljust(v, *w)
                    } else {
                        center(v, *w)
                    }
                })
                .collect::<Vec<_>>()
                .join(" │ ")
        ));
    }
    lines.push(rule("└", "┴", "┘"));
    lines.join("\n")
}

/// `format_callback_success_message`.
pub fn format_callback_success_message(callback_id: &str, result: Option<&str>) -> String {
    let mut m = format!("✅ Callback success sent for ID: {callback_id}");
    if let Some(r) = result.filter(|r| !r.is_empty()) {
        m.push_str(&format!("\nResult: {r}"));
    }
    m
}

fn push_error_lines(
    m: &mut String,
    error_type: Option<&str>,
    error_message: Option<&str>,
    error_data: Option<&str>,
) {
    for (label, v) in [
        ("Error Type", error_type),
        ("Error Message", error_message),
        ("Error Data", error_data),
    ] {
        if let Some(v) = v.filter(|v| !v.is_empty()) {
            m.push_str(&format!("\n{label}: {v}"));
        }
    }
}

/// `format_callback_failure_message`.
pub fn format_callback_failure_message(
    callback_id: &str,
    error_data: Option<&str>,
    error_type: Option<&str>,
    error_message: Option<&str>,
) -> String {
    let mut m = format!("❌ Callback failure sent for ID: {callback_id}");
    push_error_lines(&mut m, error_type, error_message, error_data);
    m
}

/// `format_callback_heartbeat_message`.
pub fn format_callback_heartbeat_message(callback_id: &str) -> String {
    format!("💓 Callback heartbeat sent for ID: {callback_id}")
}

/// `format_stop_execution_message`.
pub fn format_stop_execution_message(
    execution_arn: &str,
    error_type: Option<&str>,
    error_message: Option<&str>,
    error_data: Option<&str>,
) -> String {
    let mut m = format!("🛑 Execution stopped: {execution_arn}");
    push_error_lines(&mut m, error_type, error_message, error_data);
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn center_matches_python() {
        // "Event Type".center(19) == "     Event Type    "
        assert_eq!(center("Event Type", 19), "     Event Type    ");
        assert_eq!(center("ab", 5), "  ab ");
        assert_eq!(center("a", 4), " a  ");
        assert_eq!(center("abc", 2), "abc");
    }

    #[test]
    fn truncate_compacts_json_and_cuts() {
        assert_eq!(
            truncate_field("{\"a\": 1,  \"b\": [1, 2]}", 100),
            ("{\"a\":1,\"b\":[1,2]}".into(), false)
        );
        assert_eq!(truncate_field("\"é\"", 100), ("\"\\u00e9\"".into(), false));
        assert_eq!(truncate_field("abcdefgh", 6), ("abc...".into(), true));
    }

    #[test]
    fn repr_is_python_repr() {
        assert_eq!(
            py_repr(&json!({"Payload": {"ErrorType": "T"}, "Truncated": false})),
            "{'Payload': {'ErrorType': 'T'}, 'Truncated': False}"
        );
        assert_eq!(py_repr(&json!("it's")), "\"it's\"");
        assert_eq!(py_repr(&json!(["a\n", 1, null])), "['a\\n', 1, None]");
    }

    #[test]
    fn details_follow_upstream() {
        let e = json!({"EventType": "StepSucceeded", "StepSucceededDetails": {"RetryDetails": {"CurrentAttempt": 1}}});
        assert_eq!(format_event_details(&e), "");
        let e = json!({"EventType": "ExecutionTimedOut"});
        assert_eq!(format_event_details(&e), "Execution exceeded timeout");
        let e = json!({"EventType": "CallbackStarted", "CallbackStartedDetails": {"CallbackId": "c", "Timeout": 0, "HeartbeatTimeout": 5}});
        assert_eq!(format_event_details(&e), "Heartbeat: 5s");
    }

    #[test]
    fn empty_history_and_messages() {
        assert_eq!(
            format_execution_history(&json!({"Events": []}), "table", "a"),
            "No execution events found."
        );
        assert_eq!(
            format_callback_failure_message("c", Some("d"), Some(""), Some("m")),
            "❌ Callback failure sent for ID: c\nError Message: m\nError Data: d"
        );
    }
}
