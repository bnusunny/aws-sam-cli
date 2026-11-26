//! `samcli/lib/utils/durable_formatters.py`, byte for byte. Inputs are the botocore-parsed
//! trees from [`super::shapes`] (timestamps are `str(datetime)`); Python's truthiness,
//! `str()`, `len()` (code points), `str.center` / `ljust` and `json.dumps` are reproduced.

use serde_json::Value;

use super::pytime;
use crate::py_repr;

pub const MAX_FIELD_LENGTH: usize = 100;
pub const MAX_FIELD_LENGTH_WITH_ERROR: usize = 60;
const TRUNCATION_SUFFIX: &str = "...";

/// Python truthiness.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python `str()`.
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

fn get<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
    v.as_object().and_then(|o| o.get(k))
}

/// `d.get(k, {})` for a details dict.
fn details<'a>(v: &'a Value, k: &str) -> &'a Value {
    static EMPTY: Value = Value::Null;
    get(v, k).unwrap_or(&EMPTY)
}

fn chars(s: &str) -> usize {
    s.chars().count()
}

/// `str.center(width)` (CPython: the odd pad goes left when `width` is odd).
fn center(s: &str, width: usize) -> String {
    let len = chars(s);
    if len >= width {
        return s.to_owned();
    }
    let marg = width - len;
    let left = marg / 2 + (marg & width & 1);
    format!("{}{s}{}", " ".repeat(left), " ".repeat(marg - left))
}

fn ljust(s: &str, width: usize) -> String {
    let len = chars(s);
    format!("{s}{}", " ".repeat(width.saturating_sub(len)))
}

/// `truncate_field`: `json.dumps(json.loads(value), separators=(",", ":"))` when it loads,
/// then cut to `max_length` code points with `...`.
pub fn truncate_field(value: &str, max_length: usize) -> (String, bool) {
    let compressed =
        crate::pyjson_redump::redump_str_compact(value).unwrap_or_else(|| value.to_owned());
    if chars(&compressed) <= max_length {
        return (compressed, false);
    }
    let keep = max_length.saturating_sub(TRUNCATION_SUFFIX.len());
    let head: String = compressed.chars().take(keep).collect();
    (format!("{head}{TRUNCATION_SUFFIX}"), true)
}

/// `format_timestamp`: `%H:%M:%S`, `-` when absent.
pub fn format_timestamp(ts: Option<&Value>) -> String {
    match ts {
        None => "-".into(),
        Some(v) if !truthy(v) => "-".into(),
        Some(Value::String(s)) => pytime::hms(s).map_or_else(|| s.clone(), str::to_owned),
        Some(v) => py_str(v),
    }
}

/// `json.dumps(data, indent=2, default=str)`.
fn json_indent2(v: &Value) -> String {
    sam_template::pyjson::dumps(v, &sam_template::pyjson::DumpOptions::indented(2))
}

pub fn format_execution_history(history: &Value, format: &str, execution_arn: &str) -> String {
    if format == "json" {
        json_indent2(history)
    } else {
        format_execution_history_table(history, execution_arn)
    }
}

/// `format_execution_details`; `Err` is the text of the Python exception the summary raises
/// (mixing naive and aware datetimes).
pub fn format_execution_details(
    execution_arn: &str,
    details: &Value,
    format: &str,
) -> Result<String, String> {
    if format == "json" {
        Ok(json_indent2(details))
    } else {
        format_execution_details_summary(execution_arn, details)
    }
}

pub fn format_execution_details_summary(arn: &str, d: &Value) -> Result<String, String> {
    let mut duration = "N/A".to_owned();
    if let (Some(s), Some(e)) = (get(d, "StartTimestamp"), get(d, "EndTimestamp")) {
        if truthy(s) && truthy(e) {
            let parse = |v: &Value| v.as_str().and_then(pytime::parse_str);
            match (parse(s), parse(e)) {
                (Some((s, sa)), Some((e, ea))) if sa == ea => {
                    duration = format!("{:.2}s", (e - s) as f64 / 1e6);
                }
                (Some(_), Some(_)) => {
                    return Err("can't subtract offset-naive and offset-aware datetimes".into())
                }
                _ => return Err("unsupported operand type(s) for -: 'str' and 'str'".into()),
            }
        }
    }
    let status = get(d, "Status").map_or_else(|| "UNKNOWN".to_owned(), py_str);
    let status_display = match status.as_str() {
        "SUCCEEDED" => "SUCCEEDED ✅".to_owned(),
        "FAILED" => "FAILED ❌".to_owned(),
        "TIMED_OUT" | "STOPPED" => format!("{status} ⚠️"),
        _ => status.clone(),
    };
    let input = get(d, "InputPayload").map_or_else(|| "N/A".to_owned(), py_str);
    let name = get(d, "DurableExecutionName").map_or_else(|| "N/A".to_owned(), py_str);
    let mut summary = format!(
        "\nExecution Summary:\n=========================\nARN:      {arn}\nName:     {name}\nDuration: {duration}\nStatus:   {status_display}\nInput:    {input}"
    );
    if let Some(r) = get(d, "Result") {
        summary.push_str(&format!("\nResult:   {}", py_str(r)));
    }
    if let Some(err) = get(d, "Error") {
        let msg = get(err, "ErrorMessage").map_or_else(|| "Unknown error".to_owned(), py_str);
        let ty = get(err, "ErrorType").map_or_else(|| "Unknown".to_owned(), py_str);
        summary.push_str(&format!("\nError:    {ty}: {msg}"));
    }
    Ok(summary)
}

/// `format_event_details`.
pub fn format_event_details(event: &Value) -> String {
    let ty = get(event, "EventType").map(py_str).unwrap_or_default();
    let field = |dk: &str, k: &str| get(details(event, dk), k).filter(|v| truthy(v)).cloned();
    match ty.as_str() {
        "ExecutionStarted" => field("ExecutionStartedDetails", "ExecutionTimeout")
            .map(|t| format!("Timeout: {}s", py_str(&t)))
            .unwrap_or_default(),
        "WaitStarted" => field("WaitStartedDetails", "Duration")
            .map(|t| format!("Duration: {}s", py_str(&t)))
            .unwrap_or_default(),
        "CallbackStarted" => {
            let mut parts = Vec::new();
            if let Some(t) = field("CallbackStartedDetails", "Timeout") {
                parts.push(format!("Timeout: {}s", py_str(&t)));
            }
            if let Some(t) = field("CallbackStartedDetails", "HeartbeatTimeout") {
                parts.push(format!("Heartbeat: {}s", py_str(&t)));
            }
            parts.join(", ")
        }
        "StepSucceeded" => {
            let retry = details(details(event, "StepSucceededDetails"), "RetryDetails");
            match get(retry, "CurrentAttempt").and_then(Value::as_i64) {
                Some(n) if n != 0 && n - 1 > 0 => format!("Retries Attempted: {}", n - 1),
                _ => String::new(),
            }
        }
        "InvocationCompleted" => field("InvocationCompletedDetails", "RequestId")
            .map(|r| format!("Invocation Id: {}", py_str(&r)))
            .unwrap_or_default(),
        "ExecutionTimedOut" => match field("ExecutionTimedOutDetails", "Error") {
            Some(e) => format!("Error: {}", py_str(&e)),
            None => "Execution exceeded timeout".into(),
        },
        _ => String::new(),
    }
}

const RESULT_EVENTS: &[(&str, &str, &str)] = &[
    ("ExecutionStarted", "ExecutionStartedDetails", "Input"),
    ("StepSucceeded", "StepSucceededDetails", "Result"),
    (
        "InvocationCompleted",
        "InvocationCompletedDetails",
        "Result",
    ),
    ("ExecutionSucceeded", "ExecutionSucceededDetails", "Result"),
    ("CallbackSucceeded", "CallbackSucceededDetails", "Result"),
    (
        "ChainedInvokeSucceeded",
        "ChainedInvokeSucceededDetails",
        "Result",
    ),
    ("ContextSucceeded", "ContextSucceededDetails", "Result"),
];

/// `format_event_result`.
pub fn format_event_result(event: &Value, has_errors: bool) -> (String, bool) {
    let ty = get(event, "EventType").map(py_str).unwrap_or_default();
    let max = if has_errors {
        MAX_FIELD_LENGTH_WITH_ERROR
    } else {
        MAX_FIELD_LENGTH
    };
    let Some((_, dk, k)) = RESULT_EVENTS.iter().find(|(t, _, _)| *t == ty) else {
        return ("-".into(), false);
    };
    match get(details(event, dk), k) {
        Some(data @ Value::Object(o)) if truthy(data) => match o.get("Payload") {
            Some(p) => truncate_field(&py_str(p), max),
            None => ("-".into(), false),
        },
        Some(data) if truthy(data) => truncate_field(&py_str(data), max),
        _ => ("-".into(), false),
    }
}

const ERROR_EVENTS: &[(&str, &str)] = &[
    ("ExecutionFailed", "ExecutionFailedDetails"),
    ("ExecutionTimedOut", "ExecutionTimedOutDetails"),
    ("ExecutionStopped", "ExecutionStoppedDetails"),
    ("ContextFailed", "ContextFailedDetails"),
    ("StepFailed", "StepFailedDetails"),
    ("ChainedInvokeFailed", "ChainedInvokeFailedDetails"),
    ("ChainedInvokeTimedOut", "ChainedInvokeTimedOutDetails"),
    ("ChainedInvokeStopped", "ChainedInvokeStoppedDetails"),
    ("CallbackFailed", "CallbackFailedDetails"),
    ("CallbackTimedOut", "CallbackTimedOutDetails"),
    ("InvocationCompleted", "InvocationCompletedDetails"),
];

/// `_extract_error`.
fn extract_error(event: &Value) -> (Option<String>, bool) {
    let ty = get(event, "EventType").map(py_str).unwrap_or_default();
    let Some((_, dk)) = ERROR_EVENTS.iter().find(|(t, _)| *t == ty) else {
        return (None, false);
    };
    let Some(Value::Object(error)) = get(details(event, dk), "Error") else {
        return (None, false);
    };
    let Some(payload @ Value::Object(_)) = error.get("Payload") else {
        return (None, false);
    };
    let s = |k: &str| get(payload, k).map(py_str).unwrap_or_default();
    let (et, em) = (s("ErrorType"), s("ErrorMessage"));
    if !et.is_empty() && !em.is_empty() {
        let (v, t) = truncate_field(&format!("{et}: {em}"), MAX_FIELD_LENGTH_WITH_ERROR);
        return (Some(v), t);
    }
    let one = if et.is_empty() { em } else { et };
    if one.is_empty() {
        return (None, false);
    }
    let (v, t) = truncate_field(&one, MAX_FIELD_LENGTH_WITH_ERROR);
    (Some(v), t)
}

/// `format_execution_history_table`.
pub fn format_execution_history_table(history: &Value, execution_arn: &str) -> String {
    let events: Vec<&Value> = get(history, "Events")
        .and_then(Value::as_array)
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    if events.is_empty() {
        return "No execution events found.".into();
    }
    let has_errors = events
        .iter()
        .any(|e| extract_error(e).0.is_some_and(|s| !s.is_empty()));
    let mut any_truncated = false;
    let or_dash = |v: Option<&Value>| match v {
        Some(v) if truthy(v) => py_str(v),
        _ => "-".to_owned(),
    };
    let mut rows: Vec<Vec<String>> = Vec::new();
    for e in &events {
        let (payload, pt) = format_event_result(e, has_errors);
        any_truncated |= pt;
        let details = format_event_details(e);
        let mut row = vec![
            or_dash(get(e, "EventId")),
            or_dash(get(e, "EventType")),
            or_dash(get(e, "SubType")),
            or_dash(get(e, "Name")),
            format_timestamp(get(e, "EventTimestamp")),
            if details.is_empty() {
                "-".into()
            } else {
                details
            },
            payload,
        ];
        if has_errors {
            let (err, et) = extract_error(e);
            any_truncated |= et;
            row.push(err.filter(|s| !s.is_empty()).unwrap_or_else(|| "-".into()));
        }
        rows.push(row);
    }
    let mut table = create_table(&rows, has_errors);
    if any_truncated {
        table.push_str(&format!(
            "\n\nNote: Some fields were truncated. Use 'sam local execution history {execution_arn} --format json' to view full output."
        ));
    }
    table
}

fn create_table(rows: &[Vec<String>], has_errors: bool) -> String {
    if rows.is_empty() {
        return String::new();
    }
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
    let widths: Vec<usize> = headers
        .iter()
        .enumerate()
        .map(|(i, h)| rows.iter().map(|r| chars(&r[i])).fold(chars(h), usize::max))
        .collect();
    let rule = |l: &str, m: &str, r: &str| {
        let parts: Vec<String> = widths.iter().map(|w| "─".repeat(w + 2)).collect();
        format!("{l}{}{r}", parts.join(m))
    };
    let mut lines = vec![rule("┌", "┬", "┐")];
    let head: Vec<String> = headers
        .iter()
        .zip(&widths)
        .map(|(h, w)| center(h, *w))
        .collect();
    lines.push(format!("│ {} │", head.join(" │ ")));
    lines.push(rule("├", "┼", "┤"));
    for r in rows {
        let cells: Vec<String> = headers
            .iter()
            .enumerate()
            .map(|(i, h)| {
                if matches!(*h, "Details" | "Payload" | "Error") {
                    ljust(&r[i], widths[i])
                } else {
                    center(&r[i], widths[i])
                }
            })
            .collect();
        lines.push(format!("│ {} │", cells.join(" │ ")));
    }
    lines.push(rule("└", "┴", "┘"));
    lines.join("\n")
}

/// `format_execution_started`.
pub fn format_execution_started(execution_arn: &str) -> String {
    format!("\nDurable execution started\n=========================\nARN: {execution_arn}\n")
}

fn opt(s: Option<&str>) -> Option<&str> {
    s.filter(|s| !s.is_empty())
}

pub fn format_callback_success_message(callback_id: &str, result: Option<&str>) -> String {
    let mut m = format!("✅ Callback success sent for ID: {callback_id}");
    if let Some(r) = opt(result) {
        m.push_str(&format!("\nResult: {r}"));
    }
    m
}

fn error_lines(m: &mut String, ty: Option<&str>, msg: Option<&str>, data: Option<&str>) {
    if let Some(t) = opt(ty) {
        m.push_str(&format!("\nError Type: {t}"));
    }
    if let Some(t) = opt(msg) {
        m.push_str(&format!("\nError Message: {t}"));
    }
    if let Some(t) = opt(data) {
        m.push_str(&format!("\nError Data: {t}"));
    }
}

pub fn format_callback_failure_message(
    callback_id: &str,
    error_data: Option<&str>,
    error_type: Option<&str>,
    error_message: Option<&str>,
) -> String {
    let mut m = format!("❌ Callback failure sent for ID: {callback_id}");
    error_lines(&mut m, error_type, error_message, error_data);
    m
}

pub fn format_callback_heartbeat_message(callback_id: &str) -> String {
    format!("💓 Callback heartbeat sent for ID: {callback_id}")
}

pub fn format_stop_execution_message(
    execution_arn: &str,
    error_type: Option<&str>,
    error_message: Option<&str>,
    error_data: Option<&str>,
) -> String {
    let mut m = format!("🛑 Execution stopped: {execution_arn}");
    error_lines(&mut m, error_type, error_message, error_data);
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn center_matches_cpython() {
        // "abc".center(6) == " abc  "; "ab".center(5) == "  ab " ; "Name".center(7) == "  Name "
        assert_eq!(center("abc", 6), " abc  ");
        assert_eq!(center("ab", 5), "  ab ");
        assert_eq!(center("Name", 7), "  Name ");
        assert_eq!(center("x", 1), "x");
    }

    #[test]
    fn truncation() {
        assert_eq!(
            truncate_field("{\"a\":  1}", 100),
            ("{\"a\":1}".into(), false)
        );
        assert_eq!(truncate_field("not json", 100), ("not json".into(), false));
        let (v, t) = truncate_field(&"x".repeat(70), 60);
        assert!(t && v.len() == 60 && v.ends_with("..."));
        assert_eq!(truncate_field("\"é\"", 100).0, "\"\\u00e9\"");
    }

    #[test]
    fn messages() {
        assert_eq!(
            format_callback_failure_message("c", Some("d"), None, Some("m")),
            "❌ Callback failure sent for ID: c\nError Message: m\nError Data: d"
        );
        assert_eq!(
            format_stop_execution_message("a", Some("T"), None, None),
            "🛑 Execution stopped: a\nError Type: T"
        );
        assert_eq!(
            format_execution_history_table(&json!({}), "a"),
            "No execution events found."
        );
        let ev = json!({"EventType": "ExecutionTimedOut", "ExecutionTimedOutDetails": {}});
        assert_eq!(format_event_details(&ev), "Execution exceeded timeout");
    }
}
