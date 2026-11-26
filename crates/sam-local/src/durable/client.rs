//! `DurableFunctionsClient` (`samcli/lib/clients/lambda_client.py`): the six durable calls the
//! emulator serves, made the way botocore's `lambda` client makes them (REST-JSON paths and
//! verbs, `percent_encode`d labels, the bodies' key order and `json.dumps` spacing), and
//! botocore's error text (`ClientError`, `EndpointConnectionError`, legacy retries).

use std::time::Duration;

use serde_json::{Map, Value};

use super::shapes;
use crate::LocalError;

const API: &str = "/2025-12-01";
/// botocore's legacy retry mode: 5 attempts.
const MAX_ATTEMPTS: u32 = 5;

/// A failure, carrying upstream's exception text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DurableError {
    /// botocore `ClientError` (`code` is the service error code).
    Client { code: String, text: String },
    /// Anything else (`EndpointConnectionError`, a bad body).
    Other(String),
}

impl std::fmt::Display for DurableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DurableError::Client { text, .. } | DurableError::Other(text) => f.write_str(text),
        }
    }
}

impl From<DurableError> for LocalError {
    fn from(e: DurableError) -> Self {
        LocalError::User(e.to_string())
    }
}

/// botocore `percent_encode(value)`: everything but `A-Za-z0-9-._~` is `%XX` (UTF-8).
pub fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// One request, as botocore serializes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub operation: &'static str,
    pub method: &'static str,
    /// Path and query.
    pub path: String,
    pub body: Vec<u8>,
}

/// `{"ErrorMessage": ..}` objects in the order upstream builds them, only truthy fields.
fn error_object(fields: &[(&str, Option<&str>)], stack_trace: &[String]) -> Map<String, Value> {
    let mut m = Map::new();
    for (k, v) in fields {
        match (*k, v) {
            ("StackTrace", _) if !stack_trace.is_empty() => {
                m.insert("StackTrace".into(), Value::from(stack_trace.to_vec()));
            }
            (k, Some(v)) if !v.is_empty() && k != "StackTrace" => {
                m.insert(k.into(), Value::String((*v).to_owned()));
            }
            _ => {}
        }
    }
    m
}

fn json_body(m: Map<String, Value>) -> Vec<u8> {
    let opts = sam_template::pyjson::DumpOptions::default();
    sam_template::pyjson::dumps(&Value::Object(m), &opts).into_bytes()
}

impl Request {
    pub fn callback_success(callback_id: &str, result: Option<&str>) -> Self {
        Request {
            operation: "SendDurableExecutionCallbackSuccess",
            method: "POST",
            path: format!(
                "{API}/durable-execution-callbacks/{}/succeed",
                percent_encode(callback_id)
            ),
            body: result.unwrap_or("").as_bytes().to_vec(),
        }
    }

    pub fn callback_failure(
        callback_id: &str,
        error_data: Option<&str>,
        stack_trace: &[String],
        error_type: Option<&str>,
        error_message: Option<&str>,
    ) -> Self {
        let error = error_object(
            &[
                ("ErrorData", error_data),
                ("StackTrace", None),
                ("ErrorType", error_type),
                ("ErrorMessage", error_message),
            ],
            stack_trace,
        );
        Request {
            operation: "SendDurableExecutionCallbackFailure",
            method: "POST",
            path: format!(
                "{API}/durable-execution-callbacks/{}/fail",
                percent_encode(callback_id)
            ),
            body: json_body(error),
        }
    }

    pub fn callback_heartbeat(callback_id: &str) -> Self {
        Request {
            operation: "SendDurableExecutionCallbackHeartbeat",
            method: "POST",
            path: format!(
                "{API}/durable-execution-callbacks/{}/heartbeat",
                percent_encode(callback_id)
            ),
            body: Vec::new(),
        }
    }

    pub fn get_execution(arn: &str) -> Self {
        Request {
            operation: "GetDurableExecution",
            method: "GET",
            path: format!("{API}/durable-executions/{}", percent_encode(arn)),
            body: Vec::new(),
        }
    }

    pub fn get_history(arn: &str, include_execution_data: bool) -> Self {
        Request {
            operation: "GetDurableExecutionHistory",
            method: "GET",
            path: format!(
                "{API}/durable-executions/{}/history?IncludeExecutionData={include_execution_data}",
                percent_encode(arn)
            ),
            body: Vec::new(),
        }
    }

    pub fn stop_execution(
        arn: &str,
        error_message: Option<&str>,
        error_type: Option<&str>,
        error_data: Option<&str>,
        stack_trace: &[String],
    ) -> Self {
        let error = error_object(
            &[
                ("ErrorMessage", error_message),
                ("ErrorType", error_type),
                ("ErrorData", error_data),
                ("StackTrace", None),
            ],
            stack_trace,
        );
        Request {
            operation: "StopDurableExecution",
            method: "POST",
            path: format!("{API}/durable-executions/{}/stop", percent_encode(arn)),
            // An absent structure payload serializes as `{}`.
            body: json_body(error),
        }
    }
}

/// botocore's REST-JSON error parse: (code, message).
pub fn parse_error(status: u16, error_type_header: Option<&str>, body: &[u8]) -> (String, String) {
    let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let obj = parsed.as_object().cloned().unwrap_or_default();
    let s = |k: &str| obj.get(k).and_then(Value::as_str).map(str::to_owned);
    let message = s("message").or_else(|| s("Message")).unwrap_or_default();
    let mut code = s("__type").unwrap_or_else(|| status.to_string());
    if let Some(h) = error_type_header {
        code = h.to_owned();
    } else if obj.contains_key("code") || obj.contains_key("Code") {
        code = s("code").or_else(|| s("Code")).unwrap_or_default();
    }
    let code = code.split(':').next().unwrap_or("");
    let code = code.rsplit('#').next().unwrap_or("").to_owned();
    (code, message)
}

/// Legacy-mode retryable responses (`_retry.json` `__default__`).
fn retryable(status: u16, code: &str) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504 | 509)
        || (status == 400
            && matches!(
                code,
                "Throttling"
                    | "ThrottlingException"
                    | "ThrottledException"
                    | "RequestThrottledException"
                    | "ProvisionedThroughputExceededException"
            ))
}

/// botocore's legacy delay: `rand() * 2 ** (attempt - 1)` seconds.
fn backoff(attempt: u32) -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let r = f64::from(nanos % 1000) / 1000.0;
    Duration::from_secs_f64(r * f64::from(1u32 << (attempt - 1)))
}

/// The client: `http://{host}:{port}` (upstream `DurableFunctionsClient.create`).
#[derive(Debug, Clone)]
pub struct DurableFunctionsClient {
    pub endpoint: String,
    http: reqwest::Client,
}

impl DurableFunctionsClient {
    pub fn create(host: &str, port: u16) -> Result<Self, DurableError> {
        let endpoint = format!("http://{host}:{port}");
        tracing::debug!("Creating durable functions lambda client with endpoint: {endpoint}");
        // The emulator is local: never route it through a proxy.
        let http = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(60))
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| {
                DurableError::Other(format!("Failed to create durable functions client: {e}"))
            })?;
        Ok(DurableFunctionsClient { endpoint, http })
    }

    /// Send `req`; the parsed body of a 2xx, else upstream's error.
    pub async fn call(&self, req: &Request) -> Result<Value, DurableError> {
        Ok(self.call_with_metadata(req).await?.0)
    }

    /// [`Self::call`] plus botocore's `ResponseMetadata` (`RequestId` when the emulator sends
    /// `x-amzn-requestid`, `HTTPStatusCode`, `HTTPHeaders` lower-cased, `RetryAttempts`).
    pub async fn call_with_metadata(&self, req: &Request) -> Result<(Value, Value), DurableError> {
        let url = format!("{}{}", self.endpoint, req.path);
        let mut attempt = 1;
        loop {
            let method = if req.method == "GET" {
                reqwest::Method::GET
            } else {
                reqwest::Method::POST
            };
            let mut rq = self.http.request(method, &url);
            if !req.body.is_empty() {
                if req.body.starts_with(b"{")
                    && req.operation != "SendDurableExecutionCallbackSuccess"
                {
                    rq = rq.header("Content-Type", "application/json");
                }
                rq = rq.body(req.body.clone());
            }
            let outcome = match rq.send().await {
                Err(e) => {
                    tracing::debug!("{} request failed: {e}", req.operation);
                    None
                }
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let header = resp
                        .headers()
                        .get("x-amzn-errortype")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    let headers: Map<String, Value> = resp
                        .headers()
                        .iter()
                        .map(|(k, v)| {
                            let v = String::from_utf8_lossy(v.as_bytes()).into_owned();
                            (k.as_str().to_owned(), Value::String(v))
                        })
                        .collect();
                    match resp.bytes().await {
                        Ok(body) => Some((status, header, body.to_vec(), headers)),
                        Err(e) => {
                            tracing::debug!("{} read failed: {e}", req.operation);
                            None
                        }
                    }
                }
            };
            let last = attempt >= MAX_ATTEMPTS;
            match outcome {
                None if last => {
                    return Err(DurableError::Other(format!(
                        "Could not connect to the endpoint URL: \"{url}\""
                    )))
                }
                None => {}
                Some((status, _, body, headers)) if status < 300 => {
                    let v: Value = if body.is_empty() {
                        Value::Object(Map::new())
                    } else {
                        serde_json::from_slice(&body).map_err(|e| {
                            DurableError::Other(format!(
                                "Unable to parse response ({e}), invalid JSON received: {}",
                                String::from_utf8_lossy(&body)
                            ))
                        })?
                    };
                    let mut meta = Map::new();
                    if let Some(id) = headers.get("x-amzn-requestid") {
                        meta.insert("RequestId".into(), id.clone());
                    }
                    meta.insert("HTTPStatusCode".into(), Value::from(status));
                    meta.insert("HTTPHeaders".into(), Value::Object(headers));
                    meta.insert("RetryAttempts".into(), Value::from(attempt - 1));
                    return Ok((v, Value::Object(meta)));
                }
                Some((status, header, body, _)) => {
                    let (code, message) = parse_error(status, header.as_deref(), &body);
                    if !retryable(status, &code) || last {
                        let retry = if retryable(status, &code) {
                            format!(" (reached max retries: {})", attempt - 1)
                        } else {
                            String::new()
                        };
                        let text = format!(
                            "An error occurred ({code}) when calling the {} operation{retry}: {message}",
                            req.operation
                        );
                        return Err(DurableError::Client { code, text });
                    }
                }
            }
            tokio::time::sleep(backoff(attempt)).await;
            attempt += 1;
        }
    }

    pub async fn send_callback_success(
        &self,
        callback_id: &str,
        result: Option<&str>,
    ) -> Result<Value, DurableError> {
        self.call(&Request::callback_success(callback_id, result))
            .await
    }

    pub async fn send_callback_failure(
        &self,
        callback_id: &str,
        error_data: Option<&str>,
        stack_trace: &[String],
        error_type: Option<&str>,
        error_message: Option<&str>,
    ) -> Result<Value, DurableError> {
        let req = Request::callback_failure(
            callback_id,
            error_data,
            stack_trace,
            error_type,
            error_message,
        );
        self.call(&req).await
    }

    pub async fn send_callback_heartbeat(&self, callback_id: &str) -> Result<Value, DurableError> {
        self.call(&Request::callback_heartbeat(callback_id)).await
    }

    /// `DurableExecutionNotFound` on `ResourceNotFoundException`.
    fn not_found(arn: &str, e: DurableError) -> DurableError {
        match e {
            DurableError::Client { code, .. } if code == "ResourceNotFoundException" => {
                DurableError::Other(format!("Durable execution not found: {arn}"))
            }
            other => other,
        }
    }

    pub async fn get_durable_execution(&self, arn: &str) -> Result<Value, DurableError> {
        let v = self
            .call(&Request::get_execution(arn))
            .await
            .map_err(|e| Self::not_found(arn, e))?;
        Ok(shapes::parse("GetDurableExecutionResponse", &v))
    }

    pub async fn get_durable_execution_history(
        &self,
        arn: &str,
        include_execution_data: bool,
    ) -> Result<Value, DurableError> {
        tracing::debug!(
            "Getting durable execution history for ARN '{arn}' with include_execution_data={}",
            if include_execution_data {
                "True"
            } else {
                "False"
            }
        );
        let v = self
            .call(&Request::get_history(arn, include_execution_data))
            .await
            .map_err(|e| Self::not_found(arn, e))?;
        Ok(shapes::parse("GetDurableExecutionHistoryResponse", &v))
    }

    pub async fn stop_durable_execution(
        &self,
        arn: &str,
        error_message: Option<&str>,
        error_type: Option<&str>,
        error_data: Option<&str>,
        stack_trace: &[String],
    ) -> Result<Value, DurableError> {
        tracing::debug!("Stopping durable execution with ARN '{arn}'");
        let req = Request::stop_execution(arn, error_message, error_type, error_data, stack_trace);
        let v = self.call(&req).await?;
        Ok(shapes::parse("StopDurableExecutionResponse", &v))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_bodies_match_botocore() {
        let r = Request::get_execution("arn:aws:x/$LATEST é");
        assert_eq!(
            r.path,
            "/2025-12-01/durable-executions/arn%3Aaws%3Ax%2F%24LATEST%20%C3%A9"
        );
        let r = Request::get_history("a", true);
        assert_eq!(
            r.path,
            "/2025-12-01/durable-executions/a/history?IncludeExecutionData=true"
        );
        let st = vec!["l1".to_owned()];
        let r = Request::callback_failure("c", Some("d"), &st, Some("T"), Some("m"));
        assert_eq!(
            String::from_utf8(r.body).unwrap(),
            r#"{"ErrorData": "d", "StackTrace": ["l1"], "ErrorType": "T", "ErrorMessage": "m"}"#
        );
        let r = Request::stop_execution("a", None, None, Some(""), &[]);
        assert_eq!(r.body, b"{}");
        assert!(Request::callback_heartbeat("c").body.is_empty());
        assert_eq!(
            Request::callback_success("c", Some("é")).body,
            "é".as_bytes()
        );
    }

    #[test]
    fn error_codes() {
        assert_eq!(
            parse_error(
                404,
                Some("ResourceNotFoundException:http://x"),
                br#"{"message":"m"}"#
            ),
            ("ResourceNotFoundException".into(), "m".into())
        );
        assert_eq!(
            parse_error(400, None, br#"{"__type":"a#B","Message":"m"}"#),
            ("B".into(), "m".into())
        );
        assert_eq!(
            parse_error(418, None, b"teapot"),
            ("418".into(), String::new())
        );
        assert!(
            retryable(503, "x") && retryable(400, "ThrottlingException") && !retryable(404, "x")
        );
    }
}
