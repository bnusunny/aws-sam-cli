//! The m2 fake's non-durable Lambda function calls that `sam remote invoke` and
//! `sam remote test-event` make: `Invoke`, `GetFunctionConfiguration` and
//! `GetFunctionUrlConfig`, and `InvokeWithResponseStream` (an event stream) for a function
//! whose URL `invoke_mode` is `RESPONSE_STREAM`.
//!
//! State (case.json `seed.lambda`):
//! `{"functions": {"<name>": {"payload": <value>, "log": "<text>", "function_error": "Unhandled",
//!   "durable": true, "invoke_mode": "BUFFERED", "stream_chunks": ["..."],
//!   "tail_unsupported": true}}}`. A function is found by name or by its
//! ARN (`arn:aws:lambda:<region>:<account>:function:<name>[:<qualifier>]`). Without
//! `payload` an invocation answers with the request payload (an echo); `payload` that is a
//! string is sent as-is, anything else as JSON. Without `invoke_mode` the function has no
//! function URL (`GetFunctionUrlConfig` is a 404). `tail_unsupported` (a function on a
//! capacity provider) refuses `LogType=Tail` with Lambda's 400
//! `InvalidParameterValueException` on both invoke calls.

use super::super::*;

/// Handles `/2015-03-31/functions/...`, `/2021-10-31/functions/...` and
/// `/2021-11-15/functions/...`; `None` for anything else.
pub(crate) fn handle(req: &Request, state: &mut Value) -> Option<Response> {
    let path = url_decode(&req.path);
    let (version, rest) = path.strip_prefix('/')?.split_once("/functions/")?;
    let (name, op) = rest.rsplit_once('/')?;
    let fname = function_name(name);
    let func = state["functions"].get(&fname).cloned();
    let not_found = || {
        rest_json_err(
            404,
            "ResourceNotFoundException",
            &format!("Function not found: {}", function_arn(&fname)),
        )
    };
    Some(match (version, req.method.as_str(), op) {
        ("2015-03-31", "GET", "configuration") => match func {
            Some(f) => {
                let mut cfg = json!({
                    "FunctionName": fname,
                    "FunctionArn": function_arn(&fname),
                    "Runtime": "python3.12",
                    "Role": format!("arn:aws:iam::{ACCOUNT}:role/{fname}-role"),
                    "Handler": "app.handler",
                    "CodeSize": 1024,
                    "Timeout": 3,
                    "MemorySize": 128,
                    "LastModified": "2024-05-06T07:08:09.000+0000",
                    "Version": "$LATEST",
                    "State": "Active",
                    // `sam sync`'s `function_updated` waiter polls this.
                    "LastUpdateStatus": "Successful",
                    "PackageType": "Zip",
                });
                if f["durable"].as_bool() == Some(true) {
                    cfg["DurableConfig"] = json!({"ExecutionTimeout": 900});
                }
                json_ok(200, &cfg)
            }
            None => not_found(),
        },
        ("2021-10-31", "GET", "url") => match func.as_ref().and_then(|f| f["invoke_mode"].as_str())
        {
            Some(mode) => json_ok(
                200,
                &json!({
                    "FunctionUrl": format!("https://{fname}.lambda-url.us-east-1.on.aws/"),
                    "FunctionArn": function_arn(&fname),
                    "AuthType": "AWS_IAM",
                    "CreationTime": "2024-05-06T07:08:09.000Z",
                    "LastModifiedTime": "2024-05-06T07:08:09.000Z",
                    "InvokeMode": mode,
                }),
            ),
            None if func.is_some() => rest_json_err(
                404,
                "ResourceNotFoundException",
                "The resource you requested does not exist.",
            ),
            None => not_found(),
        },
        ("2015-03-31" | "2021-11-15", "POST", "invocations" | "response-streaming-invocations")
            if func
                .as_ref()
                .is_some_and(|f| f["tail_unsupported"].as_bool() == Some(true))
                && req.header("x-amz-log-type") == Some("Tail") =>
        {
            rest_json_err(
                400,
                "InvalidParameterValueException",
                "Tail logs are not supported for functions with a capacity provider configuration.",
            )
        }
        ("2015-03-31", "POST", "invocations") => match func {
            Some(f) => invoke(req, &f),
            None => not_found(),
        },
        ("2021-11-15", "POST", "response-streaming-invocations") => match func {
            Some(f) => invoke_stream(req, &f),
            None => not_found(),
        },
        _ => return None,
    })
}

fn invoke(req: &Request, f: &Value) -> Response {
    let ty = req
        .header("x-amz-invocation-type")
        .unwrap_or("RequestResponse");
    let mut headers = vec![
        ("Content-Type".to_owned(), "application/json".to_owned()),
        ("X-Amz-Executed-Version".to_owned(), "$LATEST".to_owned()),
    ];
    match ty {
        "Event" => return (202, headers, Vec::new()),
        "DryRun" => return (204, headers, Vec::new()),
        _ => {}
    }
    if req.header("x-amz-log-type") == Some("Tail") {
        let log = f["log"].as_str().map(str::to_owned).unwrap_or_else(|| {
            "START RequestId: 11111111-2222-3333-4444-555555555555 Version: $LATEST\n\
             END RequestId: 11111111-2222-3333-4444-555555555555\n\
             REPORT RequestId: 11111111-2222-3333-4444-555555555555\tDuration: 1.00 ms\tBilled Duration: 2 ms\tMemory Size: 128 MB\tMax Memory Used: 30 MB\t\n"
                .to_owned()
        });
        headers.push(("X-Amz-Log-Result".to_owned(), b64(log.as_bytes())));
    }
    if let Some(e) = f["function_error"].as_str() {
        headers.push(("X-Amz-Function-Error".to_owned(), e.to_owned()));
    }
    let body = match &f["payload"] {
        Value::Null => req.body.clone(),
        Value::String(s) => s.clone().into_bytes(),
        v => v.to_string().into_bytes(),
    };
    (200, headers, body)
}

/// `InvokeWithResponseStream`: one `PayloadChunk` event per `stream_chunks` entry (default:
/// the request payload as one chunk), then `InvokeComplete` (with `LogResult` for `Tail`).
fn invoke_stream(req: &Request, f: &Value) -> Response {
    let mut body = Vec::new();
    let chunks: Vec<Vec<u8>> = match f["stream_chunks"].as_array() {
        Some(a) => a
            .iter()
            .map(|c| c.as_str().unwrap_or("").as_bytes().to_vec())
            .collect(),
        None => vec![req.body.clone()],
    };
    for c in chunks {
        body.extend(event_message(
            "PayloadChunk",
            "application/octet-stream",
            &c,
        ));
    }
    let mut complete = json!({});
    if req.header("x-amz-log-type") == Some("Tail") {
        let log = f["log"].as_str().unwrap_or("streamed log line\n");
        complete["LogResult"] = json!(b64(log.as_bytes()));
    }
    if let Some(e) = f["function_error"].as_str() {
        complete["ErrorCode"] = json!(e);
        complete["ErrorDetails"] = json!("function failed");
    }
    body.extend(event_message(
        "InvokeComplete",
        "application/json",
        complete.to_string().as_bytes(),
    ));
    (
        200,
        vec![
            (
                "Content-Type".to_owned(),
                "application/vnd.amazon.eventstream".to_owned(),
            ),
            ("X-Amz-Executed-Version".to_owned(), "$LATEST".to_owned()),
        ],
        body,
    )
}

/// One `application/vnd.amazon.eventstream` message (string headers, CRC32 prelude and
/// message checksums).
fn event_message(event_type: &str, content_type: &str, payload: &[u8]) -> Vec<u8> {
    let mut headers = Vec::new();
    for (k, v) in [
        (":event-type", event_type),
        (":content-type", content_type),
        (":message-type", "event"),
    ] {
        headers.push(k.len() as u8);
        headers.extend(k.as_bytes());
        headers.push(7);
        headers.extend((v.len() as u16).to_be_bytes());
        headers.extend(v.as_bytes());
    }
    let total = 12 + headers.len() + payload.len() + 4;
    let mut m = Vec::with_capacity(total);
    m.extend((total as u32).to_be_bytes());
    m.extend((headers.len() as u32).to_be_bytes());
    let prelude_crc = crc32(&m);
    m.extend(prelude_crc.to_be_bytes());
    m.extend(headers);
    m.extend(payload);
    let crc = crc32(&m);
    m.extend(crc.to_be_bytes());
    m
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// The function name in a `FunctionName` (a name, partial or full ARN, with or without a
/// qualifier).
fn function_name(s: &str) -> String {
    let parts: Vec<&str> = s.split(':').collect();
    match parts.as_slice() {
        ["arn", _, "lambda", _, _, "function", name, ..] => (*name).to_owned(),
        [_, "function", name, ..] => (*name).to_owned(),
        [name, ..] => (*name).to_owned(),
        [] => String::new(),
    }
}

fn function_arn(name: &str) -> String {
    format!("arn:aws:lambda:us-east-1:{ACCOUNT}:function:{name}")
}

/// Standard base64 with padding.
pub(crate) fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}
