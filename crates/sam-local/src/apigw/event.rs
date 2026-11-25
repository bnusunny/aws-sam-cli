//! Request -> Lambda proxy event (`samcli/local/apigw/event_constructor.py`,
//! `samcli/local/events/api_event.py`), over a werkzeug-shaped view of the request.

use std::sync::OnceLock;

use base64::Engine;
use serde_json::{json, Map, Value};

use super::router::percent_decode;
use super::{API, HTTP};
use crate::http_server::Request;

/// The request as upstream's handlers see it through Flask/werkzeug.
#[derive(Debug, Clone, Default)]
pub struct ApiRequest {
    pub method: String,
    /// `request.path`: percent-decoded.
    pub path: String,
    /// `request.query_string`, raw.
    pub query: String,
    /// werkzeug `EnvironHeaders`: names title-cased (`X-Custom-Header`), repeated headers
    /// joined with `,`, names containing `_` dropped; arrival order.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// `request.host` (the `Host` header).
    pub host: String,
    pub remote_addr: String,
    /// `SERVER_PROTOCOL`.
    pub protocol: String,
    pub scheme: String,
    /// The matched rule in API Gateway form (`/users/{id}`), upstream's converted
    /// `request.endpoint`.
    pub endpoint: String,
    /// `request.view_args`.
    pub view_args: Vec<(String, String)>,
    /// The service port (`X-Forwarded-Port`).
    pub port: u16,
}

/// Python `str.title()`.
pub fn py_title(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_cased = false;
    for c in s.chars() {
        if c.is_alphabetic() {
            if prev_cased {
                out.extend(c.to_lowercase());
            } else {
                out.extend(c.to_uppercase());
            }
            prev_cased = true;
        } else {
            out.push(c);
            prev_cased = false;
        }
    }
    out
}

/// werkzeug's `make_environ` + `EnvironHeaders` over raw request headers.
pub fn environ_headers(raw: &[(String, String)]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for (k, v) in raw {
        if k.contains('_') {
            continue;
        }
        let name = py_title(&k.to_ascii_uppercase());
        let value = v.replace("\r\n", "");
        let special = name.eq_ignore_ascii_case("Content-Type")
            || name.eq_ignore_ascii_case("Content-Length");
        match out.iter_mut().find(|(n, _)| *n == name) {
            Some((_, prev)) if !special => *prev = format!("{prev},{value}"),
            Some((_, prev)) => *prev = value,
            None => out.push((name, value)),
        }
    }
    out.retain(|(n, v)| !((n == "Content-Type" || n == "Content-Length") && v.is_empty()));
    out
}

impl ApiRequest {
    pub fn from_http(req: &Request, port: u16) -> Self {
        ApiRequest {
            method: req.method.clone(),
            path: percent_decode(&req.path, false),
            query: req.query.clone().unwrap_or_default(),
            headers: environ_headers(&req.headers),
            body: req.body.clone(),
            host: req.host.clone(),
            remote_addr: req.remote_addr.clone(),
            protocol: req.version.clone(),
            scheme: "http".into(),
            endpoint: String::new(),
            view_args: Vec::new(),
            port,
        }
    }

    /// `request.headers.get(name)` (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// `request.mimetype`.
    pub fn mimetype(&self) -> String {
        self.header("Content-Type")
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
    }

    /// `request.args.lists()`: keys in first-seen order with all their values.
    pub fn args_lists(&self) -> Vec<(String, Vec<String>)> {
        let mut out: Vec<(String, Vec<String>)> = Vec::new();
        for (k, v) in parse_qsl(&self.query, true) {
            match out.iter_mut().find(|(n, _)| *n == k) {
                Some((_, vs)) => vs.push(v),
                None => out.push((k, vec![v])),
            }
        }
        out
    }

    /// `request.cookies` as `key=value` pairs (first value per key).
    pub fn cookies(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        for part in self.header("Cookie").unwrap_or("").split(';') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let (k, v) = part.split_once('=').unwrap_or(("", part));
            let (k, mut v) = (k.trim().to_string(), v.trim().to_string());
            if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
                v = v[1..v.len() - 1].to_string();
            }
            if !out.iter().any(|(n, _)| *n == k) {
                out.push((k, v));
            }
        }
        out
    }
}

/// `urllib.parse.parse_qsl` (`&` separators, `+` as space).
pub fn parse_qsl(q: &str, keep_blank_values: bool) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for part in q.split('&') {
        if part.is_empty() {
            continue;
        }
        let (k, v) = match part.split_once('=') {
            Some((k, v)) => (k, v),
            None if keep_blank_values => (part, ""),
            None => continue,
        };
        if v.is_empty() && !keep_blank_values {
            continue;
        }
        out.push((percent_decode(k, true), percent_decode(v, true)));
    }
    out
}

/// Request ids and times upstream computes once, as default arguments at import time.
struct Defaults {
    v1_request_id: String,
    v1_epoch_ms: u64,
    v1_time: String,
    v2_request_id: String,
    v2_epoch_s: u64,
    v2_time: String,
}

fn defaults() -> &'static Defaults {
    static D: OnceLock<Defaults> = OnceLock::new();
    D.get_or_init(|| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Defaults {
            v1_request_id: uuid4(),
            v1_epoch_ms: now.as_millis() as u64,
            v1_time: request_time(now.as_secs()),
            v2_request_id: uuid4(),
            v2_epoch_s: now.as_secs(),
            v2_time: request_time(now.as_secs()),
        }
    })
}

/// `str(uuid.uuid4())`.
pub fn uuid4() -> String {
    let mut b = [0u8; 16];
    let ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b))
        .is_ok();
    if !ok {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        b = n.to_le_bytes();
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// `(year, month, day, h, m, s)` of a Unix time (UTC).
pub fn civil(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (
        y,
        m,
        d,
        (rem / 3600) as u32,
        (rem % 3600 / 60) as u32,
        (rem % 60) as u32,
    )
}

pub const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// `datetime.now(timezone.utc).strftime("%d/%b/%Y:%H:%M:%S +0000")`.
pub fn request_time(secs: u64) -> String {
    let (y, mo, d, h, mi, s) = civil(secs);
    format!(
        "{d:02}/{}/{y}:{h:02}:{mi:02}:{s:02} +0000",
        MONTHS[(mo - 1) as usize]
    )
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn opt(v: Option<&str>) -> Value {
    v.map_or(Value::Null, |s| Value::String(s.to_string()))
}

fn obj_or_null(m: Map<String, Value>) -> Value {
    if m.is_empty() {
        Value::Null
    } else {
        Value::Object(m)
    }
}

fn should_base64_encode(binary_types: &[String], mimetype: &str) -> bool {
    binary_types.iter().any(|t| t == mimetype || t == "*/*")
}

/// The request body as upstream puts it in the event. `Err` is upstream's
/// `UnicodeDecodeError` (a non-binary body that is not UTF-8).
fn event_body(req: &ApiRequest, binary_types: &[String]) -> Result<(String, bool), ()> {
    let b64 = should_base64_encode(binary_types, &req.mimetype());
    if b64 {
        return Ok((
            base64::engine::general_purpose::STANDARD.encode(&req.body),
            true,
        ));
    }
    String::from_utf8(req.body.clone())
        .map(|s| (s, false))
        .map_err(|_| ())
}

fn view_args(req: &ApiRequest) -> Map<String, Value> {
    req.view_args
        .iter()
        .map(|(k, v)| (k.clone(), Value::String(v.clone())))
        .collect()
}

/// `RequestContext(...).to_dict()` for v1 events (and v1 authorizer contexts).
pub fn v1_context(req: &ApiRequest, stage: Option<&str>, operation_name: Option<&str>) -> Value {
    let d = defaults();
    let mut ctx = json!({
        "resourceId": "123456",
        "apiId": "1234567890",
        "resourcePath": req.endpoint,
        "httpMethod": req.method,
        "requestId": d.v1_request_id,
        "accountId": "123456789012",
        "stage": opt(stage),
        "identity": {
            "apiKey": null,
            "userArn": null,
            "cognitoAuthenticationType": null,
            "caller": null,
            "userAgent": "Custom User Agent String",
            "user": null,
            "cognitoIdentityPoolId": null,
            "cognitoAuthenticationProvider": null,
            "sourceIp": req.remote_addr,
            "accountId": null,
        },
        "extendedRequestId": null,
        "path": req.endpoint,
        "protocol": req.protocol,
        "domainName": req.host,
        "requestTimeEpoch": d.v1_epoch_ms,
        "requestTime": d.v1_time,
    });
    if let Some(op) = operation_name {
        ctx["operationName"] = Value::String(op.to_string());
    }
    ctx
}

/// `_v2_route_key`.
pub fn v2_route_key(method: &str, endpoint: &str, is_default_route: bool) -> String {
    if is_default_route {
        "$default".into()
    } else {
        format!("{method} {endpoint}")
    }
}

/// `RequestContextV2(...).to_dict()`. `fresh_time` is `_build_v2_context`'s per-request
/// time; the event constructor uses the import-time defaults.
pub fn v2_context(
    req: &ApiRequest,
    route_key: &str,
    stage: Option<&str>,
    fresh_time: bool,
) -> Value {
    let d = defaults();
    let (epoch, time) = if fresh_time {
        let n = now_secs();
        (n, request_time(n))
    } else {
        (d.v2_epoch_s, d.v2_time.clone())
    };
    json!({
        "accountId": "123456789012",
        "apiId": "1234567890",
        "http": {
            "method": req.method,
            "path": req.path,
            "protocol": "HTTP/1.1",
            "sourceIp": req.remote_addr,
            "userAgent": "Custom User Agent String",
        },
        "requestId": d.v2_request_id,
        "routeKey": route_key,
        "stage": stage.unwrap_or("$default"),
        "time": time,
        "timeEpoch": epoch,
        "domainName": "localhost",
        "domainPrefix": "localhost",
    })
}

/// `construct_v1_event`. `Err(())` is upstream's `UnicodeDecodeError`.
#[allow(clippy::result_unit_err)]
pub fn construct_v1_event(
    req: &ApiRequest,
    binary_types: &[String],
    stage_name: Option<&str>,
    stage_variables: Option<&Map<String, Value>>,
    operation_name: Option<&str>,
    api_type: &str,
) -> Result<Value, ()> {
    let (body, is_b64) = event_body(req, binary_types)?;
    let mut qs = Map::new();
    let mut mqs = Map::new();
    for (k, vs) in req.args_lists() {
        qs.insert(
            k.clone(),
            Value::String(vs.last().cloned().unwrap_or_default()),
        );
        mqs.insert(k, Value::from(vs));
    }
    let mut headers = Map::new();
    let mut mheaders = Map::new();
    for (k, v) in &req.headers {
        headers.insert(k.clone(), Value::String(v.clone()));
        mheaders.insert(k.clone(), json!([v]));
    }
    headers.insert(
        "X-Forwarded-Proto".into(),
        Value::String(req.scheme.clone()),
    );
    mheaders.insert("X-Forwarded-Proto".into(), json!([req.scheme]));
    headers.insert(
        "X-Forwarded-Port".into(),
        Value::String(req.port.to_string()),
    );
    mheaders.insert("X-Forwarded-Port".into(), json!([req.port.to_string()]));
    let context = v1_context(req, stage_name, operation_name);
    let mut ev = json!({
        "httpMethod": req.method,
        "body": if body.is_empty() { Value::Null } else { Value::String(body) },
        "resource": req.endpoint,
        "requestContext": context,
        "queryStringParameters": obj_or_null(qs),
        "multiValueQueryStringParameters": obj_or_null(mqs),
        "headers": obj_or_null(headers),
        "multiValueHeaders": obj_or_null(mheaders),
        "pathParameters": obj_or_null(view_args(req)),
        "stageVariables": stage_variables.cloned().map_or(Value::Null, obj_or_null),
        "path": req.path,
        "isBase64Encoded": is_b64,
    });
    if api_type == HTTP {
        ev["version"] = Value::String("1.0".into());
    }
    debug_assert!(api_type == API || api_type == HTTP);
    Ok(ev)
}

/// `construct_v2_event_http`. `Err(())` is upstream's `UnicodeDecodeError`.
#[allow(clippy::result_unit_err)]
pub fn construct_v2_event_http(
    req: &ApiRequest,
    binary_types: &[String],
    stage_name: Option<&str>,
    stage_variables: Option<&Map<String, Value>>,
    route_key: &str,
) -> Result<Value, ()> {
    let (body, is_b64) = event_body(req, binary_types)?;
    let qs: Map<String, Value> = req
        .args_lists()
        .into_iter()
        .map(|(k, vs)| (k, Value::String(vs.join(","))))
        .collect();
    let cookies: Vec<Value> = req
        .cookies()
        .into_iter()
        .map(|(k, v)| Value::String(format!("{k}={v}")))
        .collect();
    let mut headers = Map::new();
    for (k, v) in &req.headers {
        headers.insert(k.clone(), Value::String(v.clone()));
    }
    headers.insert(
        "X-Forwarded-Proto".into(),
        Value::String(req.scheme.clone()),
    );
    headers.insert(
        "X-Forwarded-Port".into(),
        Value::String(req.port.to_string()),
    );
    let mut ev = json!({
        "version": "2.0",
        "routeKey": route_key,
        "rawPath": req.path,
        "rawQueryString": req.query,
        "cookies": cookies,
        "headers": headers,
        "requestContext": v2_context(req, route_key, stage_name, false),
        "body": body,
        "pathParameters": Value::Object(view_args(req)),
        "stageVariables": stage_variables.cloned().map_or(Value::Null, Value::Object),
        "isBase64Encoded": is_b64,
    });
    if !qs.is_empty() {
        ev["queryStringParameters"] = Value::Object(qs);
    }
    Ok(ev)
}

/// Recursively sorted keys (`json.dumps(event, sort_keys=True)`).
pub fn sort_keys(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), sort_keys(&m[k])))
                    .collect(),
            )
        }
        Value::Array(a) => Value::Array(a.iter().map(sort_keys).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> ApiRequest {
        ApiRequest {
            method: "GET".into(),
            path: "/users/42".into(),
            query: "name=a&name=b&flag&x=1+2".into(),
            headers: environ_headers(&[
                ("host".into(), "127.0.0.1:3000".into()),
                ("x-custom-header".into(), "v1".into()),
                ("x-custom-header".into(), "v2".into()),
                ("my_header".into(), "dropped".into()),
                ("cookie".into(), "c1=x; c2=\"y\"".into()),
            ]),
            body: Vec::new(),
            host: "127.0.0.1:3000".into(),
            remote_addr: "127.0.0.1".into(),
            protocol: "HTTP/1.1".into(),
            scheme: "http".into(),
            endpoint: "/users/{id}".into(),
            view_args: vec![("id".into(), "42".into())],
            port: 3000,
        }
    }

    #[test]
    fn headers_follow_werkzeug_environ() {
        let r = request();
        assert_eq!(
            r.headers,
            vec![
                ("Host".to_string(), "127.0.0.1:3000".to_string()),
                ("X-Custom-Header".into(), "v1,v2".into()),
                ("Cookie".into(), "c1=x; c2=\"y\"".into()),
            ]
        );
        assert_eq!(py_title("X-AMZ-DATE2X"), "X-Amz-Date2X");
    }

    /// Port of tests/unit/local/apigw/test_event_constructor.py shapes (v1).
    #[test]
    fn v1_event_shape() {
        let ev = construct_v1_event(&request(), &[], Some("Prod"), None, None, API).unwrap();
        assert_eq!(ev["httpMethod"], "GET");
        assert_eq!(ev["body"], Value::Null);
        assert_eq!(ev["resource"], "/users/{id}");
        assert_eq!(ev["path"], "/users/42");
        assert_eq!(ev["pathParameters"], json!({"id": "42"}));
        assert_eq!(
            ev["queryStringParameters"],
            json!({"name": "b", "flag": "", "x": "1 2"})
        );
        assert_eq!(
            ev["multiValueQueryStringParameters"],
            json!({"name": ["a", "b"], "flag": [""], "x": ["1 2"]})
        );
        assert_eq!(ev["headers"]["X-Forwarded-Port"], "3000");
        assert_eq!(ev["headers"]["X-Forwarded-Proto"], "http");
        assert_eq!(ev["multiValueHeaders"]["X-Custom-Header"], json!(["v1,v2"]));
        assert_eq!(ev["requestContext"]["stage"], "Prod");
        assert_eq!(ev["requestContext"]["path"], "/users/{id}");
        assert_eq!(ev["requestContext"]["domainName"], "127.0.0.1:3000");
        assert_eq!(ev["stageVariables"], Value::Null);
        assert_eq!(ev["isBase64Encoded"], false);
        assert!(ev.get("version").is_none());
        assert!(ev["requestContext"].get("operationName").is_none());
        let ev = construct_v1_event(&request(), &[], None, None, None, HTTP).unwrap();
        assert_eq!(ev["version"], "1.0");
    }

    #[test]
    fn v2_event_shape() {
        let mut r = request();
        r.body = b"hello".to_vec();
        r.headers.push(("Content-Type".into(), "image/png".into()));
        let ev = construct_v2_event_http(&r, &["image/png".into()], None, None, "GET /users/{id}")
            .unwrap();
        assert_eq!(ev["version"], "2.0");
        assert_eq!(ev["rawQueryString"], "name=a&name=b&flag&x=1+2");
        assert_eq!(
            ev["queryStringParameters"],
            json!({"name": "a,b", "flag": "", "x": "1 2"})
        );
        assert_eq!(ev["cookies"], json!(["c1=x", "c2=y"]));
        assert_eq!(ev["body"], "aGVsbG8=");
        assert_eq!(ev["isBase64Encoded"], true);
        assert_eq!(ev["requestContext"]["stage"], "$default");
        assert_eq!(ev["requestContext"]["http"]["path"], "/users/42");
        r.view_args.clear();
        r.query.clear();
        let ev = construct_v2_event_http(&r, &[], None, None, "$default").unwrap();
        assert_eq!(ev["pathParameters"], json!({}));
        assert!(ev.get("queryStringParameters").is_none());
        r.body = vec![0xff];
        assert!(construct_v2_event_http(&r, &[], None, None, "$default").is_err());
    }

    #[test]
    fn times_and_ids() {
        assert_eq!(request_time(0), "01/Jan/1970:00:00:00 +0000");
        assert_eq!(request_time(1_764_072_000), "25/Nov/2025:12:00:00 +0000");
        let u = uuid4();
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "4");
    }
}
