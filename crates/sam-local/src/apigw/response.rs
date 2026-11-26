//! Lambda proxy output -> HTTP response (`LocalApigwService._parse_v1_payload_format_lambda_output`,
//! `_parse_v2_payload_format_lambda_output`, `_merge_response_headers`,
//! `_should_base64_decode_body`, `LambdaOutputParser.is_lambda_error_response`) and the fixed
//! error responses of `service_error_responses.py`.

use base64::Engine;
use serde_json::{Map, Value};

use super::{py_str, truthy, API, HTTP};
use crate::http_server::Response;

/// `LambdaResponseParseException`, with upstream's message (logged, never sent). An
/// [`ParseError::unhandled`] one is a Python exception upstream does not catch: Flask logs
/// `Exception on <path> [<method>]` with its traceback and answers 502.
#[derive(Debug, Clone, PartialEq)]
pub struct ParseError(pub String);

const UNHANDLED: &str = "\u{0}unhandled:";

impl ParseError {
    /// An uncaught Python exception, `"<Type>: <message>"`.
    pub fn unhandled(exc: impl std::fmt::Display) -> Self {
        ParseError(format!("{UNHANDLED}{exc}"))
    }
    /// The `"<Type>: <message>"` of an uncaught exception.
    pub fn exception(&self) -> Option<&str> {
        self.0.strip_prefix(UNHANDLED)
    }
}

/// Status, headers (werkzeug `Headers`, multi-valued, in order) and body.
#[derive(Debug, Clone, PartialEq)]
pub struct Parsed {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Flask `jsonify(body)` with `status` (compact, sorted keys, trailing newline).
pub fn jsonify(status: u16, message: &str) -> Response {
    let mut m = Map::new();
    m.insert("message".into(), Value::String(message.to_string()));
    let mut body = sam_template::pyjson::dumps_compact_sorted(&Value::Object(m));
    body.push('\n');
    Response::json(status, body)
}

/// `ServiceErrorResponses.route_not_found` (werkzeug 404 and 405).
pub fn route_not_found() -> Response {
    jsonify(403, "Missing Authentication Token")
}
/// `lambda_failure_response` (and Flask's 500 handler).
pub fn lambda_failure() -> Response {
    jsonify(502, "Internal server error")
}
/// `lambda_body_failure_response`: the function returned a Lambda error.
pub fn lambda_body_failure() -> Response {
    jsonify(500, "Internal server error")
}
/// `lambda_not_found_response`.
pub fn lambda_not_found() -> Response {
    jsonify(502, "No function defined for resource method")
}
/// `not_implemented_locally`.
pub fn not_implemented_locally(message: &str) -> Response {
    jsonify(501, message)
}
/// `container_creation_failed`.
pub fn container_creation_failed(message: &str) -> Response {
    jsonify(501, message)
}
/// `missing_lambda_auth_identity_sources`.
pub fn missing_identity_sources() -> Response {
    jsonify(401, "Unauthorized")
}
/// `lambda_authorizer_unauthorized`.
pub fn authorizer_unauthorized() -> Response {
    jsonify(403, "User is not authorized to access this resource")
}

/// `LambdaOutputParser.is_lambda_error_response`.
pub fn is_lambda_error_response(out: &[u8]) -> bool {
    let Ok(Value::Object(m)) = serde_json::from_slice::<Value>(out) else {
        return false;
    };
    let has = |k: &str| m.contains_key(k);
    let core = has("errorMessage") && has("errorType");
    let known = ["errorMessage", "errorType", "stackTrace", "cause"]
        .iter()
        .filter(|k| has(k))
        .count();
    core && (known == m.len() || m.len() == 3)
}

/// werkzeug `_str_header_value`: `str(value)`, refusing CR/LF ("Header values must not
/// contain newline characters", a `ValueError` that upstream's 500 handler turns into 502).
fn header_value(v: &Value) -> Result<String, ParseError> {
    let s = py_str(v);
    if s.contains(['\r', '\n']) {
        return Err(ParseError::unhandled(
            "ValueError: Header values must not contain newline characters.",
        ));
    }
    Ok(s)
}

/// werkzeug `Headers(mapping)`: list values add one header each. Anything but a dict fails
/// (upstream raises from `Headers`/indexing, and its 500 handler answers 502).
fn headers_from(map: Option<&Value>, out: &mut Vec<(String, String)>) -> Result<(), ParseError> {
    match map {
        None => Ok(()),
        Some(Value::Object(m)) => {
            for (k, v) in m {
                match v {
                    Value::Array(a) => {
                        for x in a {
                            out.push((k.clone(), header_value(x)?));
                        }
                    }
                    other => out.push((k.clone(), header_value(other)?)),
                }
            }
            Ok(())
        }
        Some(other) => Err(not_a_dict(other)),
    }
}

/// What upstream raises for `headers` / `multiValueHeaders` that are not a dict.
fn not_a_dict(v: &Value) -> ParseError {
    ParseError::unhandled(match v {
        Value::Array(_) => "TypeError: list indices must be integers or slices, not str",
        Value::String(_) => "TypeError: string indices must be integers, not 'str'",
        Value::Bool(_) => "TypeError: 'bool' object is not iterable",
        Value::Number(n) if n.is_f64() => "TypeError: 'float' object is not iterable",
        _ => "TypeError: 'int' object is not iterable",
    })
}

fn has_header(h: &[(String, String)], name: &str) -> bool {
    h.iter().any(|(k, _)| k.eq_ignore_ascii_case(name))
}

/// Python `needle in haystack` for JSON values: list membership, substring for two strings,
/// key membership for a dict; anything else is a `TypeError` (`Err`).
fn py_contains(haystack: &Value, needle: &Value) -> Result<bool, ParseError> {
    match (haystack, needle) {
        (Value::Array(a), n) => Ok(a.contains(n)),
        (Value::String(h), Value::String(n)) => Ok(h.contains(n.as_str())),
        (Value::Object(o), Value::String(n)) => Ok(o.contains_key(n)),
        (h, _) => Err(ParseError::unhandled(format!(
            "TypeError: argument of type '{}' is not iterable",
            match h {
                Value::Bool(_) => "bool",
                Value::Number(n) if n.is_f64() => "float",
                Value::Number(_) => "int",
                Value::Null => "NoneType",
                _ => "str",
            }
        ))),
    }
}

/// `_merge_response_headers`.
pub fn merge_response_headers(
    headers: Option<&Value>,
    multi: Option<&Value>,
) -> Result<Vec<(String, String)>, ParseError> {
    let mut out = Vec::new();
    headers_from(multi, &mut out)?;
    let multi_obj = multi.and_then(Value::as_object);
    match headers {
        None => {}
        Some(Value::Object(h)) => {
            for (k, v) in h {
                if let Some(m) = multi_obj.and_then(|m| m.get(k)) {
                    if py_contains(m, v)? {
                        continue;
                    }
                }
                out.push((k.clone(), header_value(v)?));
            }
        }
        Some(other) => return Err(not_a_dict(other)),
    }
    Ok(out)
}

/// Python `base64.b64decode` (non-validating: non-alphabet characters are dropped; bad
/// padding fails).
pub fn py_b64decode(s: &str) -> Option<Vec<u8>> {
    let filtered: String = s
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '+' || *c == '/' || *c == '=')
        .collect();
    base64::engine::general_purpose::STANDARD
        .decode(filtered.as_bytes())
        .ok()
}

fn status_of(v: Option<&Value>) -> Result<u16, ParseError> {
    let bad = || ParseError("statusCode must be a positive int".into());
    let n: i64 = match v {
        None | Some(Value::Null) => 200,
        Some(v) if !truthy(Some(v)) => 200,
        Some(Value::Number(n)) => match n.as_i64() {
            Some(i) => i,
            None => n.as_f64().map(|f| f.trunc() as i64).ok_or_else(bad)?,
        },
        Some(Value::Bool(true)) => 1,
        Some(Value::String(s)) => py_int(s).ok_or_else(bad)?,
        Some(_) => return Err(bad()),
    };
    if n <= 0 {
        return Err(bad());
    }
    u16::try_from(n).map_err(|_| bad())
}

/// Python `int(str)`: surrounding whitespace, an optional sign, and digits with single
/// underscores between them (`"2_01"` is 201).
fn py_int(s: &str) -> Option<i64> {
    let t = s.trim();
    let (neg, digits) = match t.as_bytes().first()? {
        b'-' => (true, &t[1..]),
        b'+' => (false, &t[1..]),
        _ => (false, t),
    };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
        || !digits.chars().all(|c| c.is_ascii_digit() || c == '_')
    {
        return None;
    }
    let n: i64 = digits.replace('_', "").parse().ok()?;
    Some(if neg { -n } else { n })
}

fn body_text(body: Option<&Value>) -> Option<String> {
    match body {
        None | Some(Value::Null) => {
            tracing::warn!("Lambda returned empty body!");
            None
        }
        Some(v) if !truthy(Some(v)) => None,
        Some(v) => Some(py_str(v)),
    }
}

/// werkzeug `MIMEAccept.best_match`: the first offered type the `Accept` header accepts
/// with the highest quality.
pub fn best_match(accept: Option<&str>, offered: &[String]) -> Option<String> {
    let accept = accept?;
    let mut items: Vec<(String, f64)> = Vec::new();
    for part in accept.split(',') {
        let mut it = part.split(';');
        let v = it.next().unwrap_or("").trim().to_ascii_lowercase();
        if v.is_empty() {
            continue;
        }
        let mut q = 1.0;
        for p in it {
            if let Some(x) = p.trim().strip_prefix("q=") {
                q = x.trim().parse().unwrap_or(1.0);
            }
        }
        items.push((v, q));
    }
    let mut best: Option<(String, f64)> = None;
    for server in offered {
        let s = server
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        for (client, q) in &items {
            if *q <= 0.0 || best.as_ref().is_some_and(|(_, bq)| q <= bq) {
                continue;
            }
            let matches = client == "*/*"
                || client == "*"
                || *client == s
                || client
                    .strip_suffix("/*")
                    .is_some_and(|t| s.split('/').next() == Some(t));
            if matches {
                best = Some((server.clone(), *q));
            }
        }
    }
    best.map(|(s, _)| s)
}

/// `_parse_v1_payload_format_lambda_output`.
pub fn parse_v1(
    output: &[u8],
    binary_types: &[String],
    accept: Option<&str>,
    event_type: &str,
) -> Result<Parsed, ParseError> {
    let json: Value = serde_json::from_slice(output)
        .map_err(|_| ParseError("Lambda response must be valid json".into()))?;
    let Value::Object(obj) = &json else {
        return Err(ParseError(format!(
            "Lambda returned {} instead of dict",
            py_type(&json)
        )));
    };
    if event_type == HTTP && obj.get("statusCode").is_none_or(Value::is_null) {
        return Err(ParseError(format!(
            "Invalid API Gateway Response Key: statusCode is not in {}",
            crate::py_repr(&json)
        )));
    }
    let status_v = obj.get("statusCode");
    let mut headers = merge_response_headers(
        obj.get("headers").filter(|v| truthy(Some(v))),
        obj.get("multiValueHeaders").filter(|v| truthy(Some(v))),
    )?;
    let body = obj.get("body");
    if body.is_none_or(Value::is_null) {
        tracing::warn!("Lambda returned empty body!");
    }
    let is_b64 = base64_encoded(event_type, obj)?;
    let status = status_of(status_v)?;
    let body = match body {
        Some(v) if truthy(Some(v)) => Some(py_str(v)),
        _ => None,
    };
    let mut allowed = vec![
        "statusCode",
        "body",
        "headers",
        "multiValueHeaders",
        "isBase64Encoded",
        "cookies",
    ];
    if event_type == API {
        allowed.push("base64Encoded");
    }
    let invalid: Vec<&String> = obj
        .keys()
        .filter(|k| !allowed.contains(&k.as_str()))
        .collect();
    if event_type == API && !invalid.is_empty() {
        let names: Vec<Value> = invalid
            .iter()
            .map(|k| Value::String((*k).clone()))
            .collect();
        return Err(ParseError(format!(
            "Invalid API Gateway Response Keys: {{{}}} in {}",
            names
                .iter()
                .map(crate::py_repr)
                .collect::<Vec<_>>()
                .join(", "),
            crate::py_repr(&json)
        )));
    }
    if !headers.iter().any(|(k, _)| k == "Content-Type") && !has_header(&headers, "Content-Type") {
        tracing::info!("No Content-Type given. Defaulting to 'application/json'.");
        headers.push(("Content-Type".into(), "application/json".into()));
    }
    let decode = if event_type == HTTP {
        is_b64
    } else {
        let types: Vec<String> = headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("Content-Type"))
            .map(|(_, v)| v.clone())
            .collect();
        let best = best_match(accept, &types);
        is_b64 && best.is_some_and(|b| binary_types.iter().any(|t| *t == b || t == "*/*"))
    };
    let body = match body {
        Some(b) if decode => py_b64decode(&b).unwrap_or_else(|| b.into_bytes()),
        Some(b) => b.into_bytes(),
        None => Vec::new(),
    };
    Ok(Parsed {
        status,
        headers,
        body,
    })
}

fn py_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "<class 'NoneType'>",
        Value::Bool(_) => "<class 'bool'>",
        Value::Number(n) if n.is_f64() => "<class 'float'>",
        Value::Number(_) => "<class 'int'>",
        Value::String(_) => "<class 'str'>",
        Value::Array(_) => "<class 'list'>",
        Value::Object(_) => "<class 'dict'>",
    }
}

/// `get_base_64_encoded`.
fn base64_encoded(event_type: &str, obj: &Map<String, Value>) -> Result<bool, ParseError> {
    let (v, field) = match (obj.get("base64Encoded"), obj.get("isBase64Encoded")) {
        (Some(v), _) if event_type == API && !v.is_null() => (v.clone(), "base64Encoded"),
        (_, Some(v)) if !v.is_null() => (v.clone(), "isBase64Encoded"),
        _ => (Value::Bool(false), "isBase64Encoded"),
    };
    match &v {
        Value::Bool(b) => Ok(*b),
        Value::String(s) if ["true", "True"].contains(&s.as_str()) => Ok(true),
        Value::String(s) if ["false", "False"].contains(&s.as_str()) => Ok(false),
        other => Err(ParseError(format!(
            "Invalid API Gateway Response Key: {} is not a valid{field}",
            super::py_str(other)
        ))),
    }
}

/// `_parse_v2_payload_format_lambda_output`.
pub fn parse_v2(output: &[u8]) -> Result<Parsed, ParseError> {
    let json: Value = serde_json::from_slice(output)
        .map_err(|_| ParseError("Lambda response must be valid json".into()))?;
    let (obj, body) = match &json {
        Value::Object(o) => {
            let body = if o.contains_key("statusCode") {
                o.get("body").cloned()
            } else {
                Some(Value::String(sam_template::pyjson::dumps(
                    &json,
                    &Default::default(),
                )))
            };
            (o.clone(), body)
        }
        other => (Map::new(), Some(other.clone())),
    };
    let body = body_text(body.as_ref());
    let mut headers = Vec::new();
    headers_from(obj.get("headers").filter(|v| truthy(Some(v))), &mut headers)?;
    if let Some(Value::Array(cookies)) = obj.get("cookies") {
        for c in cookies {
            headers.push(("Set-Cookie".into(), header_value(c)?));
        }
    }
    let is_b64 = truthy(obj.get("isBase64Encoded"));
    let status = status_of(obj.get("statusCode"))?;
    if !has_header(&headers, "Content-Type") {
        tracing::info!("No Content-Type given. Defaulting to 'application/json'.");
        headers.push(("Content-Type".into(), "application/json".into()));
    }
    let body = match body {
        Some(b) if is_b64 => py_b64decode(&b).unwrap_or_else(|| b.into_bytes()),
        Some(b) => b.into_bytes(),
        None => Vec::new(),
    };
    Ok(Parsed {
        status,
        headers,
        body,
    })
}

/// `BaseLocalService.service_response`: Flask's default `Content-Type` replaced by the
/// given headers (werkzeug `Headers.update`). `Content-Length` is left to the server.
pub fn service_response(body: Vec<u8>, headers: Vec<(String, String)>, status: u16) -> Response {
    let mut out: Vec<(String, String)> = Vec::new();
    if !has_header(&headers, "Content-Type") {
        out.push(("Content-Type".into(), "text/html; charset=utf-8".into()));
    }
    out.extend(
        headers
            .into_iter()
            .filter(|(k, _)| !k.eq_ignore_ascii_case("Content-Length")),
    );
    Response {
        status,
        headers: out,
        body,
    }
}

/// `headers.update(cors_headers)`: each CORS header replaces any same-named one.
pub fn update_headers(headers: &mut Vec<(String, String)>, new: Vec<(String, String)>) {
    for (k, v) in new {
        headers.retain(|(n, _)| !n.eq_ignore_ascii_case(&k));
        headers.push((k, v));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p1(s: &str) -> Result<Parsed, ParseError> {
        parse_v1(s.as_bytes(), &[], None, API)
    }

    #[test]
    fn review_m1_bad_output_variants_match_upstream() {
        // CRLF in a value, and headers that are not a dict: upstream 502 (parse error here).
        assert!(
            p1(r#"{"statusCode":200,"headers":{"X-A":"a\r\nSet-Cookie: e=1"},"body":"x"}"#)
                .is_err()
        );
        assert!(p1(r#"{"statusCode":200,"headers":["x"],"body":"x"}"#).is_err());
        assert!(parse_v2(br#"{"statusCode":200,"headers":{"X":"a\nb"}}"#).is_err());
        // int("2_01") == 201; "2__01" and "2.5" are not ints.
        assert_eq!(
            p1(r#"{"statusCode":"2_01","body":"x"}"#).unwrap().status,
            201
        );
        assert_eq!(p1(r#"{"statusCode":" +7 ","body":"x"}"#).unwrap().status, 7);
        assert!(p1(r#"{"statusCode":"2__01","body":"x"}"#).is_err());
        assert!(p1(r#"{"statusCode":"2.5","body":"x"}"#).is_err());
        // "b" in "abc": the header value is dropped, one X: abc.
        let p = p1(
            r#"{"statusCode":200,"multiValueHeaders":{"X":"abc"},"headers":{"X":"b"},"body":"x"}"#,
        )
        .unwrap();
        let xs: Vec<&str> = p
            .headers
            .iter()
            .filter(|(k, _)| k == "X")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(xs, ["abc"]);
        // `1 in 5`: TypeError upstream.
        assert!(p1(
            r#"{"statusCode":200,"multiValueHeaders":{"X":5},"headers":{"X":1},"body":"x"}"#
        )
        .is_err());
    }

    #[test]
    fn unsendable_responses_are_detected() {
        let ok = crate::http_server::Response::new(200, "x");
        assert!(ok.is_sendable());
        let big = crate::http_server::Response::new(1000, "x");
        assert!(!big.is_sendable());
        let mut bad = crate::http_server::Response::new(200, "x");
        bad.headers.push(("Bad Name".into(), "v".into()));
        assert!(!bad.is_sendable());
    }

    /// Ports of tests/unit/local/apigw/test_local_apigw_service.py response parsing cases.
    #[test]
    fn v1_parsing() {
        let r = p1(r#"{"statusCode": 200, "headers": {"X": "1"}, "body": "hi"}"#).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(
            r.headers,
            vec![
                ("X".to_string(), "1".to_string()),
                ("Content-Type".into(), "application/json".into())
            ]
        );
        assert_eq!(r.body, b"hi");
        // statusCode defaults to 200, may be a numeric string; bad ones fail.
        assert_eq!(p1(r#"{"body": "x"}"#).unwrap().status, 200);
        assert_eq!(p1(r#"{"statusCode": "201"}"#).unwrap().status, 201);
        assert!(p1(r#"{"statusCode": -1}"#).is_err());
        assert!(p1(r#"{"statusCode": "abc"}"#).is_err());
        // Not JSON, not a dict, unknown keys (REST only).
        assert!(p1("not json").is_err());
        assert!(p1(r#""a string""#).is_err());
        assert!(p1(r#"{"statusCode": 200, "foo": 1}"#).is_err());
        assert!(parse_v1(br#"{"statusCode": 200, "foo": 1}"#, &[], None, HTTP).is_ok());
        assert!(parse_v1(br#"{"body": "x"}"#, &[], None, HTTP).is_err());
        // Non-string bodies are str()'d as Python does.
        assert_eq!(p1(r#"{"body": {"a": 1}}"#).unwrap().body, b"{'a': 1}");
        assert!(p1(r#"{"isBase64Encoded": "yes"}"#).is_err());
    }

    #[test]
    fn v1_multi_value_headers_merge() {
        let r = p1(
            r#"{"headers": {"A": "1", "B": "x"}, "multiValueHeaders": {"A": ["1", "2"], "C": ["3"]}}"#,
        )
        .unwrap();
        assert_eq!(
            r.headers,
            vec![
                ("A".to_string(), "1".to_string()),
                ("A".into(), "2".into()),
                ("C".into(), "3".into()),
                ("B".into(), "x".into()),
                ("Content-Type".into(), "application/json".into()),
            ]
        );
    }

    #[test]
    fn v1_binary_needs_accept_and_binary_type() {
        let out = br#"{"statusCode": 200, "headers": {"Content-Type": "image/png"}, "body": "aGk=", "isBase64Encoded": true}"#;
        let types = vec!["image/png".to_string()];
        assert_eq!(
            parse_v1(out, &types, Some("image/png"), API).unwrap().body,
            b"hi"
        );
        assert_eq!(parse_v1(out, &types, None, API).unwrap().body, b"aGk=");
        assert_eq!(
            parse_v1(out, &[], Some("image/png"), API).unwrap().body,
            b"aGk="
        );
        assert_eq!(parse_v1(out, &[], None, HTTP).unwrap().body, b"hi");
    }

    #[test]
    fn v2_inference() {
        let r = parse_v2(br#"{"hello": "v2"}"#).unwrap();
        assert_eq!(
            (r.status, r.body.as_slice()),
            (200, &br#"{"hello": "v2"}"#[..])
        );
        let r = parse_v2(br#""plain""#).unwrap();
        assert_eq!(r.body, b"plain");
        let r = parse_v2(br#"{"statusCode": 204, "cookies": ["a=1", "b=2"]}"#).unwrap();
        assert_eq!(r.status, 204);
        assert_eq!(r.body, b"");
        assert_eq!(
            r.headers,
            vec![
                ("Set-Cookie".to_string(), "a=1".to_string()),
                ("Set-Cookie".into(), "b=2".into()),
                ("Content-Type".into(), "application/json".into()),
            ]
        );
        let r =
            parse_v2(br#"{"statusCode": 200, "body": "aGk=", "isBase64Encoded": true}"#).unwrap();
        assert_eq!(r.body, b"hi");
        assert!(parse_v2(b"").is_err());
    }

    #[test]
    fn error_bodies_are_flask_jsonify() {
        let r = route_not_found();
        assert_eq!(r.status, 403);
        assert_eq!(r.body, b"{\"message\":\"Missing Authentication Token\"}\n");
        assert_eq!(lambda_failure().status, 502);
        assert!(is_lambda_error_response(
            br#"{"errorMessage": "x", "errorType": "E", "stackTrace": []}"#
        ));
        assert!(!is_lambda_error_response(br#"{"errorMessage": "x"}"#));
    }
}
