//! `sam remote invoke` (upstream `samcli/lib/remote_invoke`, `samcli/commands/remote/
//! remote_invoke_context.py`): resolve the target resource from `--stack-name` and/or the
//! resource id, then invoke a Lambda function or start (and wait for) a Step Functions
//! execution, writing what upstream's response/log consumers write.

use std::sync::{Arc, Mutex};

use aws_sdk_cloudformation as cfn;
use aws_sdk_kinesis as kinesis;
use aws_sdk_lambda as lambda;
use aws_sdk_schemas as schemas;
use aws_sdk_sfn as sfn;
use aws_sdk_sqs as sqs;
use base64::Engine;
use indexmap::IndexMap;
use serde_json::{json, Map, Value};

use sam_template::pyjson::{self, DumpOptions};

use lambda::config::interceptors::AfterDeserializationInterceptorContextRef;
use lambda::config::{ConfigBag, Intercept, RuntimeComponents};
use lambda::error::{ProvideErrorMetadata, SdkError};

pub const AWS_LAMBDA_FUNCTION: &str = "AWS::Lambda::Function";
pub const AWS_STEPFUNCTIONS_STATEMACHINE: &str = "AWS::StepFunctions::StateMachine";
pub const AWS_SQS_QUEUE: &str = "AWS::SQS::Queue";
pub const AWS_KINESIS_STREAM: &str = "AWS::Kinesis::Stream";
const AWS_CLOUDFORMATION_STACK: &str = "AWS::CloudFormation::Stack";
/// `RESOURCES_PRIORITY_ORDER`.
const PRIORITY: [&str; 4] = [
    AWS_LAMBDA_FUNCTION,
    AWS_STEPFUNCTIONS_STATEMACHINE,
    AWS_SQS_QUEUE,
    AWS_KINESIS_STREAM,
];
/// `SUPPORTED_SERVICES` (ARN service -> resource type), in upstream's order.
const SUPPORTED_SERVICES: [(&str, &str); 4] = [
    ("lambda", AWS_LAMBDA_FUNCTION),
    ("states", AWS_STEPFUNCTIONS_STATEMACHINE),
    ("sqs", AWS_SQS_QUEUE),
    ("kinesis", AWS_KINESIS_STREAM),
];
/// `SFN_EXECUTION_WAIT_TIME` (seconds).
const SFN_WAIT: u64 = 2;

/// What the command prints, in order: upstream's response consumer (stdout), log consumer
/// (stderr) and its `LOG` calls (bare messages on stderr at INFO and above).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Out {
    Stdout(String),
    Stderr(String),
    Info(String),
    Warn(String),
    Error(String),
    Debug(String),
}

/// A failure, worded as upstream's `UserException` message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteError(pub String);

impl std::fmt::Display for RemoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

pub type Result<T> = std::result::Result<T, RemoteError>;

pub(crate) fn err<T>(msg: impl Into<String>) -> Result<T> {
    Err(RemoteError(msg.into()))
}

/// `CloudFormationResourceSummary`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceSummary {
    pub resource_type: String,
    pub logical_id: String,
    pub physical_id: String,
}

/// The raw HTTP response of the last call (botocore's `ResponseMetadata` and the body as
/// sent, for `--output json`).
#[derive(Debug, Clone, Default)]
pub struct RawResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
struct Capture(Arc<Mutex<Option<RawResponse>>>);

impl Intercept for Capture {
    fn name(&self) -> &'static str {
        "SamRemoteResponseCapture"
    }

    fn read_after_deserialization(
        &self,
        ctx: &AfterDeserializationInterceptorContextRef<'_>,
        _rc: &RuntimeComponents,
        _cfg: &mut ConfigBag,
    ) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let r = ctx.response();
        let raw = RawResponse {
            status: r.status().as_u16(),
            headers: r
                .headers()
                .iter()
                .map(|(k, v)| (k.to_ascii_lowercase(), v.to_owned()))
                .collect(),
            body: r.body().bytes().map(<[u8]>::to_vec).unwrap_or_default(),
        };
        *self.0.lock().unwrap() = Some(raw);
        Ok(())
    }
}

/// The clients `sam remote` uses, from one `SdkConfig`.
pub struct Remote {
    pub cfn: cfn::Client,
    pub lambda: lambda::Client,
    pub sfn: sfn::Client,
    pub schemas: schemas::Client,
    pub sqs: sqs::Client,
    pub kinesis: kinesis::Client,
    capture: Capture,
}

impl Remote {
    pub fn from_config(cfg: &aws_config::SdkConfig) -> Self {
        let capture = Capture::default();
        Remote {
            cfn: cfn::Client::new(cfg),
            lambda: lambda::Client::from_conf(
                lambda::config::Builder::from(cfg)
                    .interceptor(capture.clone())
                    .build(),
            ),
            sfn: sfn::Client::from_conf(
                sfn::config::Builder::from(cfg)
                    .interceptor(capture.clone())
                    .build(),
            ),
            schemas: schemas::Client::new(cfg),
            sqs: sqs::Client::from_conf(
                sqs::config::Builder::from(cfg)
                    .interceptor(capture.clone())
                    .build(),
            ),
            kinesis: kinesis::Client::from_conf(
                kinesis::config::Builder::from(cfg)
                    .interceptor(capture.clone())
                    .build(),
            ),
            capture,
        }
    }

    fn last_raw(&self) -> RawResponse {
        self.capture.0.lock().unwrap().clone().unwrap_or_default()
    }
}

/// `str(botocore ClientError)` for an SDK error of `operation`.
pub fn client_error<E, R>(operation: &str, e: &SdkError<E, R>) -> String
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
    R: std::fmt::Debug,
{
    match e {
        SdkError::ServiceError(_) => format!(
            "An error occurred ({}) when calling the {operation} operation: {}",
            e.code().unwrap_or("Unknown"),
            e.message().unwrap_or("")
        ),
        other => lambda::error::DisplayErrorContext(other).to_string(),
    }
}

/// The service error code, if the service answered with one.
pub fn error_code<E, R>(e: &SdkError<E, R>) -> Option<String>
where
    E: ProvideErrorMetadata,
{
    match e {
        SdkError::ServiceError(_) => e.code().map(str::to_owned),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------
// Resource resolution (RemoteInvokeContext._populate_resource_summary)

/// `ARNParts`: `(service, resource_id)`, `None` when `s` is not an ARN.
fn arn_parts(s: &str) -> Option<(String, String)> {
    let re = regex::Regex::new(
        r"^arn:([a-zA-Z0-9_-]+):([a-zA-Z0-9_-]+):([a-zA-Z0-9_-]*):([a-zA-Z0-9_-]*)(?::([a-zA-Z0-9_-]+))?(?::(.+))",
    )
    .expect("static regex");
    let c = re.captures(s)?;
    let service = c.get(2).map(|m| m.as_str().to_owned()).unwrap_or_default();
    let rest = c.get(6).map_or("", |m| m.as_str());
    // `resource-type:resource-id`, `resource-type/resource-id` (Kinesis `stream/<name>`),
    // or a bare `resource-id`.
    let id = match (c.get(5), rest.split_once('/')) {
        (Some(_), _) | (None, None) => rest,
        (None, Some((_, id))) => id,
    };
    Some((service, id.to_owned()))
}

/// `get_resource_summaries`: every resource of the stack (and its nested stacks, keyed
/// `Parent/Child`), optionally filtered by type.
async fn resource_summaries(
    r: &Remote,
    stack_name: &str,
    types: Option<&[&str]>,
    prefix: Option<&str>,
) -> std::result::Result<
    IndexMap<String, ResourceSummary>,
    SdkError<
        cfn::operation::list_stack_resources::ListStackResourcesError,
        cfn::config::http::HttpResponse,
    >,
> {
    let mut out = IndexMap::new();
    let mut token: Option<String> = None;
    let mut rows = Vec::new();
    loop {
        let resp = r
            .cfn
            .list_stack_resources()
            .stack_name(stack_name)
            .set_next_token(token.clone())
            .send()
            .await?;
        for s in resp.stack_resource_summaries() {
            rows.push(ResourceSummary {
                resource_type: s.resource_type().unwrap_or_default().to_owned(),
                logical_id: s.logical_resource_id().unwrap_or_default().to_owned(),
                physical_id: s.physical_resource_id().unwrap_or_default().to_owned(),
            });
        }
        token = resp.next_token().map(str::to_owned);
        if token.is_none() {
            break;
        }
    }
    for s in rows {
        if s.resource_type == AWS_CLOUDFORMATION_STACK {
            let nested = match prefix {
                Some(p) => format!("{p}/{}", s.logical_id),
                None => s.logical_id.clone(),
            };
            let inner =
                Box::pin(resource_summaries(r, &s.physical_id, types, Some(&nested))).await?;
            out.extend(inner);
        }
        if types.is_some_and(|t| !t.contains(&s.resource_type.as_str())) {
            continue;
        }
        let key = match prefix {
            Some(p) => format!("{p}/{}", s.logical_id),
            None => s.logical_id.clone(),
        };
        out.insert(key, s);
    }
    Ok(out)
}

fn stack_error<E: ProvideErrorMetadata + std::error::Error + 'static, R: std::fmt::Debug>(
    stack_name: &str,
    e: SdkError<E, R>,
) -> RemoteError {
    if error_code(&e).as_deref() == Some("ValidationError") {
        RemoteError(format!(
            "Invalid --stack-name parameter. Stack with id '{stack_name}' does not exist"
        ))
    } else {
        RemoteError(client_error("ListStackResources", &e))
    }
}

/// `RemoteInvokeContext._populate_resource_summary`; `Ok(None)` when a logical id is not
/// in the stack (upstream then raises `missing_resource_exception`).
pub async fn resolve(
    r: &Remote,
    stack_name: Option<&str>,
    resource_id: Option<&str>,
    log: &mut dyn FnMut(Out),
) -> Result<Option<ResourceSummary>> {
    let stack_name = stack_name.filter(|s| !s.is_empty());
    let resource_id = resource_id.filter(|s| !s.is_empty());
    match (stack_name, resource_id) {
        (None, None) => {
            err("Either --stack-name option or resource_id argument should be provided")
        }
        (Some(stack), None) => single_resource(r, stack, log).await.map(Some),
        (None, Some(id)) => from_physical_id(r, id).await.map(Some),
        (Some(stack), Some(id)) => {
            let all = resource_summaries(r, stack, None, None)
                .await
                .map_err(|e| stack_error(stack, e))?;
            Ok(all.get(id).cloned())
        }
    }
}

/// `missing_resource_exception`.
pub fn missing_resource(stack_name: Option<&str>, resource_id: Option<&str>) -> RemoteError {
    RemoteError(format!(
        "Can't find resource information from stack name ({}) and resource id ({})",
        stack_name.unwrap_or("None"),
        resource_id.unwrap_or("None")
    ))
}

async fn single_resource(
    r: &Remote,
    stack: &str,
    log: &mut dyn FnMut(Out),
) -> Result<ResourceSummary> {
    log(Out::Debug(format!(
        "Trying to get single resource with {PRIORITY:?} type in {stack} stack since no resource id is provided"
    )));
    let all = resource_summaries(r, stack, Some(&PRIORITY), None)
        .await
        .map_err(|e| stack_error(stack, e))?;
    if all.len() == 1 {
        return Ok(all[0].clone());
    }
    if all.len() > 1 {
        for ty in PRIORITY {
            let of: Vec<&ResourceSummary> =
                all.values().filter(|s| s.resource_type == ty).collect();
            if of.len() == 1 {
                return Ok(of[0].clone());
            }
            if of.len() > 1 {
                return err(format!(
                    "{stack} contains more than one resource that could be used with remote invoke, please provide resource_id argument to resolve ambiguity."
                ));
            }
        }
    }
    err(format!(
        "{stack} stack has no resources that can be used with remote invoke."
    ))
}

async fn from_physical_id(r: &Remote, id: &str) -> Result<ResourceSummary> {
    if let Some((service, arn_resource)) = arn_parts(id) {
        let Some((_, ty)) = SUPPORTED_SERVICES.iter().find(|(s, _)| *s == service) else {
            let dict = SUPPORTED_SERVICES
                .iter()
                .map(|(s, t)| format!("'{s}': '{t}'"))
                .collect::<Vec<_>>()
                .join(", ");
            return err(format!(
                "{service} is not supported service, please use an ARN for following services, {{{dict}}}"
            ));
        };
        let resource_id = match *ty {
            AWS_KINESIS_STREAM => arn_resource,
            // `get_queue_url_from_arn`
            AWS_SQS_QUEUE => match r.sqs.get_queue_url().queue_name(&arn_resource).send().await {
                Ok(o) => o.queue_url().unwrap_or_default().to_owned(),
                Err(_) => {
                    return err(format!(
                        "Can't find exact resource information with given {id}. Please provide the correct ARN or --stack-name to resolve the ambiguity."
                    ))
                }
            },
            _ => id.to_owned(),
        };
        return Ok(ResourceSummary {
            resource_type: (*ty).to_owned(),
            logical_id: resource_id.clone(),
            physical_id: resource_id,
        });
    }
    let found = match r
        .cfn
        .describe_stack_resources()
        .physical_resource_id(id)
        .send()
        .await
    {
        Ok(resp) => resp
            .stack_resources()
            .iter()
            .find(|s| s.physical_resource_id() == Some(id))
            .map(|s| ResourceSummary {
                resource_type: s.resource_type().unwrap_or_default().to_owned(),
                logical_id: s.logical_resource_id().unwrap_or_default().to_owned(),
                physical_id: s.physical_resource_id().unwrap_or_default().to_owned(),
            }),
        Err(_) => None,
    };
    found.ok_or_else(|| {
        RemoteError(format!(
            "Can't find exact resource information with given {id}. Please provide full resource ARN or --stack-name to resolve the ambiguity."
        ))
    })
}

// ---------------------------------------------------------------------------------------
// Invocation

/// `RemoteInvokeExecutionInfo`.
#[derive(Debug, Clone, Default)]
pub struct InvokeInput {
    /// `--event` (or the remote test event).
    pub payload: Option<String>,
    /// `--event-file` contents; when set, sent as-is.
    pub payload_file: Option<String>,
    pub tenant_id: Option<String>,
    pub durable_execution_name: Option<String>,
    /// `--parameter` key/values, in order (later keys win, as `dict.update`).
    pub parameters: IndexMap<String, String>,
    pub output_json: bool,
}

/// Whether `resolve` needs no AWS client: a Lambda, Step Functions or Kinesis ARN (or an
/// ARN of an unsupported service) without `--stack-name`. Upstream then creates its first
/// client (and meets a missing region) only in the executor, after [`executor_message`].
pub fn resolves_offline(stack_name: Option<&str>, resource_id: Option<&str>) -> bool {
    if stack_name.is_some_and(|s| !s.is_empty()) {
        return false;
    }
    resource_id.and_then(arn_parts).is_some_and(|(service, _)| {
        SUPPORTED_SERVICES
            .iter()
            .find(|(s, _)| *s == service)
            .is_none_or(|(_, ty)| *ty != AWS_SQS_QUEUE)
    })
}

/// The executor factory's `LOG.info` line, logged just before it creates its client.
pub fn executor_message(summary: &ResourceSummary) -> String {
    let what = match summary.resource_type.as_str() {
        AWS_LAMBDA_FUNCTION => "Invoking Lambda Function",
        AWS_STEPFUNCTIONS_STATEMACHINE => "Invoking Step Function",
        AWS_SQS_QUEUE => "Sending message to SQS queue",
        _ => "Putting record to Kinesis data stream",
    };
    format!("{what} {}", summary.logical_id)
}

/// `RemoteInvokeContext.run`.
pub async fn run(
    r: &Remote,
    summary: &ResourceSummary,
    input: InvokeInput,
    out: &mut dyn FnMut(Out),
) -> Result<()> {
    match summary.resource_type.as_str() {
        AWS_LAMBDA_FUNCTION => invoke_lambda(r, summary, input, out).await,
        AWS_STEPFUNCTIONS_STATEMACHINE => start_sfn(r, summary, input, out).await,
        AWS_SQS_QUEUE => send_sqs(r, summary, input, out).await,
        AWS_KINESIS_STREAM => put_kinesis(r, summary, input, out).await,
        other => {
            out(Out::Error(format!(
                "Can't find remote invoke executor instance for resource {} for type {other}",
                summary.logical_id
            )));
            err(format!(
                "Resource type {other} is not supported for remote invoke."
            ))
        }
    }
}

/// `DefaultConvertToJSON`: an empty event is `{}`, a non-JSON event becomes a JSON string.
fn convert_to_json(input: &InvokeInput, out: &mut dyn FnMut(Out)) -> String {
    if let Some(f) = &input.payload_file {
        return f.clone();
    }
    let payload = match input.payload.as_deref() {
        None | Some("") => {
            out(Out::Debug(
                "Input event not found, invoking resource with an empty event".into(),
            ));
            "{}".to_owned()
        }
        Some(p) => p.to_owned(),
    };
    if serde_json::from_str::<Value>(&payload).is_ok() {
        return payload;
    }
    let json_value = pyjson::dumps(&Value::String(payload.clone()), &DumpOptions::default());
    out(Out::Info(format!(
        "Auto converting value '{payload}' into JSON '{json_value}'. If you don't want auto-conversion, please provide a JSON string as event"
    )));
    json_value
}

/// botocore `ResponseMetadata` for a raw response.
fn response_metadata(raw: &RawResponse) -> Value {
    let mut m = Map::new();
    let header = |k: &str| {
        raw.headers
            .iter()
            .find(|(h, _)| h == k)
            .map(|(_, v)| v.clone())
    };
    if let Some(id) = header("x-amzn-requestid").or_else(|| header("x-amz-request-id")) {
        m.insert("RequestId".into(), json!(id));
    }
    if let Some(h) = header("x-amz-id-2") {
        m.insert("HostId".into(), json!(h));
    }
    m.insert("HTTPStatusCode".into(), json!(raw.status));
    let mut headers = Map::new();
    for (k, v) in &raw.headers {
        headers.insert(k.clone(), json!(v));
    }
    m.insert("HTTPHeaders".into(), Value::Object(headers));
    m.insert("RetryAttempts".into(), json!(0));
    Value::Object(m)
}

fn dumps_indent2(v: &Value) -> String {
    pyjson::dumps(v, &DumpOptions::indented(2))
}

/// Lambda `Invoke` keys botocore accepts besides `FunctionName` and `Payload`.
const LAMBDA_INVOKE_KEYS: [&str; 8] = [
    "FunctionName",
    "InvocationType",
    "LogType",
    "ClientContext",
    "DurableExecutionName",
    "Payload",
    "Qualifier",
    "TenantId",
];

async fn invoke_lambda(
    r: &Remote,
    summary: &ResourceSummary,
    mut input: InvokeInput,
    out: &mut dyn FnMut(Out),
) -> Result<()> {
    out(Out::Info(executor_message(summary)));
    let fname = summary.physical_id.as_str();
    // `_is_durable_function`
    match r
        .lambda
        .get_function_configuration()
        .function_name(fname)
        .send()
        .await
    {
        Ok(cfg) => {
            if cfg.durable_config().is_some() {
                input
                    .parameters
                    .entry("Qualifier".into())
                    .or_insert_with(|| "$LATEST".into());
            }
        }
        Err(e) => out(Out::Info(format!(
            "Failed to get function configuration for {fname}: {}",
            client_error("GetFunctionConfiguration", &e)
        ))),
    }
    // `_is_function_invoke_mode_response_stream`
    let streaming = match r
        .lambda
        .get_function_url_config()
        .function_name(fname)
        .send()
        .await
    {
        Ok(url) => url.invoke_mode().map(|m| m.as_str()) == Some("RESPONSE_STREAM"),
        Err(_) => false,
    };
    let payload = convert_to_json(&input, out);
    // `validate_action_parameters`
    let mut params: IndexMap<String, String> = IndexMap::new();
    params.insert("InvocationType".into(), "RequestResponse".into());
    params.insert("LogType".into(), "Tail".into());
    if let Some(t) = &input.tenant_id {
        params.insert("TenantId".into(), t.clone());
    }
    if let Some(d) = &input.durable_execution_name {
        params.insert("DurableExecutionName".into(), d.clone());
    }
    for (k, v) in &input.parameters {
        match k.as_str() {
            "FunctionName" => out(Out::Warn(
                "FunctionName is defined using the value provided for resource_id argument."
                    .into(),
            )),
            "Payload" => out(Out::Warn(
                "Payload is defined using the value provided for either --event or --event-file options."
                    .into(),
            )),
            _ => {
                params.insert(k.clone(), v.clone());
            }
        }
    }
    if streaming {
        unknown_key(&params, &LAMBDA_STREAM_KEYS, ["FunctionName", "Payload"])?;
        return invoke_lambda_stream(r, fname, payload, &params, input.output_json, out).await;
    }
    unknown_key(&params, &LAMBDA_INVOKE_KEYS, ["FunctionName", "Payload"])?;
    let send = |params: &IndexMap<String, String>| {
        let p = |k: &str| params.get(k).cloned();
        r.lambda
            .invoke()
            .function_name(fname)
            .payload(lambda::primitives::Blob::new(payload.clone().into_bytes()))
            .set_invocation_type(p("InvocationType").map(|v| v.as_str().into()))
            .set_log_type(p("LogType").map(|v| v.as_str().into()))
            .set_client_context(p("ClientContext"))
            .set_qualifier(p("Qualifier"))
            .set_tenant_id(p("TenantId"))
            .set_durable_execution_name(p("DurableExecutionName"))
            .send()
    };
    let resp = match send(&params).await {
        Ok(r) => r,
        Err(e) => {
            let text = client_error("Invoke", &e);
            let mut code = error_code(&e);
            if is_tail_logs_unsupported(code.as_deref(), &text) {
                params.shift_remove("LogType");
                match send(&params).await {
                    Ok(resp) => return finish_invoke(r, resp, input.output_json, out),
                    Err(retry) => code = error_code(&retry),
                }
            }
            return boto_call_error(code.as_deref(), text);
        }
    };
    finish_invoke(r, resp, input.output_json, out)
}

/// `_execute_boto_call`'s retry condition: Lambda refuses `LogType=Tail` for a function on
/// a capacity provider (Lambda Managed Instances).
fn is_tail_logs_unsupported(code: Option<&str>, text: &str) -> bool {
    code == Some("InvalidParameterValueException")
        && text.contains("Tail logs are not supported for functions")
}

/// `_execute_boto_call`'s error mapping. After a failed retry the code is the retry's while
/// the text stays the first `ClientError`'s, as upstream words it.
fn boto_call_error<T>(code: Option<&str>, text: String) -> Result<T> {
    match code {
        Some("ValidationException") => err(format!(
            "Invalid parameter value provided. {}",
            text.replace("(ValidationException) ", "")
        )),
        _ => err(text),
    }
}

/// The buffered `Invoke` response, as `--output json` or text.
fn finish_invoke(
    r: &Remote,
    resp: lambda::operation::invoke::InvokeOutput,
    output_json: bool,
    out: &mut dyn FnMut(Out),
) -> Result<()> {
    if output_json {
        let raw = r.last_raw();
        let mut m = Map::new();
        m.insert("ResponseMetadata".into(), response_metadata(&raw));
        m.insert("StatusCode".into(), json!(resp.status_code()));
        if let Some(v) = resp.function_error() {
            m.insert("FunctionError".into(), json!(v));
        }
        if let Some(v) = resp.log_result() {
            m.insert("LogResult".into(), json!(v));
        }
        if let Some(v) = resp.executed_version() {
            m.insert("ExecutedVersion".into(), json!(v));
        }
        if let Some(v) = resp.durable_execution_arn() {
            m.insert("DurableExecutionArn".into(), json!(v));
        }
        let body = resp
            .payload()
            .map(|b| String::from_utf8_lossy(b.as_ref()).into_owned())
            .unwrap_or_default();
        m.insert("Payload".into(), json!(body));
        out(Out::Stdout(dumps_indent2(&Value::Object(m))));
        return Ok(());
    }
    if let Some(log) = resp.log_result().filter(|l| !l.is_empty()) {
        out(Out::Stderr(process_log_result(log)));
    }
    let body = resp
        .payload()
        .map(|b| String::from_utf8_lossy(b.as_ref()).into_owned())
        .unwrap_or_default();
    out(Out::Stdout(body));
    Ok(())
}

/// `InvokeWithResponseStream` keys botocore accepts (`DurableExecutionName` is not one).
const LAMBDA_STREAM_KEYS: [&str; 7] = [
    "FunctionName",
    "LogType",
    "ClientContext",
    "Qualifier",
    "Payload",
    "TenantId",
    "InvocationType",
];

/// `LambdaInvokeWithResponseStreamExecutor` (+ `LambdaStreamResponseConverter` for json).
async fn invoke_lambda_stream(
    r: &Remote,
    fname: &str,
    payload: String,
    params: &IndexMap<String, String>,
    output_json: bool,
    out: &mut dyn FnMut(Out),
) -> Result<()> {
    use lambda::types::InvokeWithResponseStreamResponseEvent as Ev;
    let send = |params: &IndexMap<String, String>| {
        let p = |k: &str| params.get(k).cloned();
        r.lambda
            .invoke_with_response_stream()
            .function_name(fname)
            .payload(lambda::primitives::Blob::new(payload.clone().into_bytes()))
            .set_invocation_type(p("InvocationType").map(|v| v.as_str().into()))
            .set_log_type(p("LogType").map(|v| v.as_str().into()))
            .set_client_context(p("ClientContext"))
            .set_qualifier(p("Qualifier"))
            .set_tenant_id(p("TenantId"))
            .send()
    };
    let mut params = params.clone();
    let mut resp = match send(&params).await {
        Ok(r) => r,
        Err(e) => {
            let text = client_error("InvokeWithResponseStream", &e);
            let mut code = error_code(&e);
            let mut retried = None;
            if is_tail_logs_unsupported(code.as_deref(), &text) {
                params.shift_remove("LogType");
                match send(&params).await {
                    Ok(r) => retried = Some(r),
                    Err(retry) => code = error_code(&retry),
                }
            }
            match retried {
                Some(r) => r,
                None => return boto_call_error(code.as_deref(), text),
            }
        }
    };
    let raw = r.last_raw();
    let mut events: Vec<Value> = Vec::new();
    let mut utf8 = Utf8Chunks::default();
    loop {
        let ev = resp
            .event_stream
            .recv()
            .await
            .map_err(|e| RemoteError(lambda::error::DisplayErrorContext(&e).to_string()))?;
        let Some(ev) = ev else { break };
        match ev {
            Ev::PayloadChunk(c) => {
                let text = utf8.push(c.payload().map(|b| b.as_ref()).unwrap_or_default());
                if output_json {
                    events.push(json!({"PayloadChunk": {"Payload": text}}));
                } else {
                    out(Out::Stdout(text));
                }
            }
            Ev::InvokeComplete(c) => {
                let rest = utf8.finish();
                if !rest.is_empty() {
                    if output_json {
                        events.push(json!({"PayloadChunk": {"Payload": rest}}));
                    } else {
                        out(Out::Stdout(rest));
                    }
                }
                if output_json {
                    let mut m = Map::new();
                    if let Some(v) = c.error_code() {
                        m.insert("ErrorCode".into(), json!(v));
                    }
                    if let Some(v) = c.error_details() {
                        m.insert("ErrorDetails".into(), json!(v));
                    }
                    if let Some(v) = c.log_result() {
                        m.insert("LogResult".into(), json!(v));
                    }
                    events.push(json!({"InvokeComplete": m}));
                } else if let Some(log) = c.log_result() {
                    out(Out::Stderr(process_log_result(log)));
                }
            }
            _ => {}
        }
    }
    let rest = utf8.finish();
    if !rest.is_empty() {
        if output_json {
            events.push(json!({"PayloadChunk": {"Payload": rest}}));
        } else {
            out(Out::Stdout(rest));
        }
    }
    if output_json {
        let mut m = Map::new();
        m.insert("ResponseMetadata".into(), response_metadata(&raw));
        m.insert("StatusCode".into(), json!(resp.status_code));
        if let Some(v) = &resp.executed_version {
            m.insert("ExecutedVersion".into(), json!(v));
        }
        if let Some(v) = &resp.response_stream_content_type {
            m.insert("ResponseStreamContentType".into(), json!(v));
        }
        m.insert("EventStream".into(), Value::Array(events));
        out(Out::Stdout(dumps_indent2(&Value::Object(m))));
    }
    Ok(())
}

/// Decodes a payload chunk stream as UTF-8, holding back a character split across chunks
/// until the rest of it arrives (each chunk is decoded on its own upstream, which raises
/// `UnicodeDecodeError` on a split character). Bytes that can never be UTF-8 become U+FFFD.
#[derive(Default)]
struct Utf8Chunks {
    pending: Vec<u8>,
}

impl Utf8Chunks {
    /// The text of `chunk` up to the last complete character.
    fn push(&mut self, chunk: &[u8]) -> String {
        self.pending.extend_from_slice(chunk);
        let keep = match std::str::from_utf8(&self.pending) {
            Ok(_) => 0,
            Err(e) if e.error_len().is_none() => self.pending.len() - e.valid_up_to(),
            Err(_) => incomplete_tail(&self.pending),
        };
        let tail = self.pending.split_off(self.pending.len() - keep);
        let text = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending = tail;
        text
    }

    /// Whatever is still held back (an incomplete character at the end of the stream).
    fn finish(&mut self) -> String {
        let text = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        text
    }
}

/// The length of an incomplete (but so far valid) UTF-8 sequence at the end of `b`.
fn incomplete_tail(b: &[u8]) -> usize {
    for back in 1..=3.min(b.len()) {
        let lead = b[b.len() - back];
        let need = match lead {
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            0x80..=0xBF => continue,
            _ => return 0,
        };
        let tail = &b[b.len() - back..];
        return if need > back
            && std::str::from_utf8(tail)
                .err()
                .is_some_and(|e| e.error_len().is_none())
        {
            back
        } else {
            0
        };
    }
    0
}

/// `_process_log_result`.
fn process_log_result(log: &str) -> String {
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(log)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&decoded) {
        if let (Some(g), Some(s)) = (m.get("logGroup"), m.get("logStreamName")) {
            let show = |v: &Value| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            return format!(
                "Function logs are available in CloudWatch Logs:\nLog Group: {}\nLog Stream: {}\n\n",
                show(g),
                show(s)
            );
        }
    }
    decoded
}

/// `DescribeExecutionOutput` member order (botocore builds the parsed dict in it).
const DESCRIBE_EXECUTION_MEMBERS: [&str; 20] = [
    "executionArn",
    "stateMachineArn",
    "name",
    "status",
    "startDate",
    "stopDate",
    "input",
    "inputDetails",
    "output",
    "outputDetails",
    "traceHeader",
    "mapRunArn",
    "error",
    "cause",
    "stateMachineVersionArn",
    "stateMachineAliasArn",
    "redriveCount",
    "redriveDate",
    "redriveStatus",
    "redriveStatusReason",
];
const SFN_START_KEYS: [&str; 4] = ["stateMachineArn", "name", "input", "traceHeader"];

async fn start_sfn(
    r: &Remote,
    summary: &ResourceSummary,
    input: InvokeInput,
    out: &mut dyn FnMut(Out),
) -> Result<()> {
    out(Out::Info(executor_message(summary)));
    let payload = convert_to_json(&input, out);
    let mut params: IndexMap<String, String> = IndexMap::new();
    for (k, v) in &input.parameters {
        match k.as_str() {
            "stateMachineArn" => out(Out::Warn(
                "stateMachineArn is defined using the value provided for resource_id argument."
                    .into(),
            )),
            "input" => out(Out::Warn(
                "input is defined using the value provided for either --event or --event-file options."
                    .into(),
            )),
            _ => {
                params.insert(k.clone(), v.clone());
            }
        }
    }
    if params.get("name").is_none_or(|n| n.is_empty()) {
        params.insert(
            "name".into(),
            format!("sam_remote_invoke_{}", local_timestamp()),
        );
    }
    if let Some(bad) = params
        .keys()
        .find(|k| !SFN_START_KEYS.contains(&k.as_str()))
    {
        let valid = SFN_START_KEYS
            .iter()
            .filter(|k| !matches!(**k, "stateMachineArn" | "input"))
            .copied()
            .collect::<Vec<_>>()
            .join(", ");
        return err(format!(
            "Invalid parameter key provided. Parameter validation failed:\nUnknown parameter in input: \"{bad}\", must be one of: {valid}"
        ));
    }
    let started = r
        .sfn
        .start_execution()
        .state_machine_arn(&summary.physical_id)
        .set_name(params.get("name").cloned())
        .input(payload)
        .set_trace_header(params.get("traceHeader").cloned())
        .send()
        .await
        .map_err(|e| RemoteError(client_error("StartExecution", &e)))?;
    let arn = started.execution_arn().to_owned();
    let desc = loop {
        let d = r
            .sfn
            .describe_execution()
            .execution_arn(&arn)
            .send()
            .await
            .map_err(|e| RemoteError(client_error("DescribeExecution", &e)))?;
        out(Out::Debug(format!(
            "ExecutionArn: {arn}, status: {}",
            d.status().as_str()
        )));
        tokio::time::sleep(std::time::Duration::from_secs(SFN_WAIT)).await;
        if d.status().as_str() != "RUNNING" {
            break d;
        }
    };
    if input.output_json {
        let raw = r.last_raw();
        let body: Map<String, Value> = serde_json::from_slice(&raw.body).unwrap_or_default();
        let mut m = Map::new();
        for k in DESCRIBE_EXECUTION_MEMBERS {
            if let Some(v) = body.get(k) {
                let v = match k {
                    "startDate" | "stopDate" => json!(py_datetime(v)),
                    _ => v.clone(),
                };
                m.insert(k.to_owned(), v);
            }
        }
        m.insert("ResponseMetadata".into(), response_metadata(&raw));
        out(Out::Stdout(dumps_indent2(&Value::Object(m))));
        return Ok(());
    }
    if let Some(o) = desc.output().filter(|o| !o.is_empty()) {
        out(Out::Stdout(o.to_owned()));
        return Ok(());
    }
    if let Some(e) = desc.error().filter(|e| !e.is_empty()) {
        out(Out::Stderr(format!(
            "The execution failed due to the error: {e} and cause: {}",
            desc.cause().unwrap_or("")
        )));
    }
    Ok(())
}

/// The awsJson body as botocore's parsed dict (members in `order`) + `ResponseMetadata`.
fn json_protocol_output(raw: &RawResponse, order: &[&str]) -> Value {
    let body: Map<String, Value> = serde_json::from_slice(&raw.body).unwrap_or_default();
    let mut m = Map::new();
    for k in order {
        if let Some(v) = body.get(*k) {
            m.insert((*k).to_owned(), v.clone());
        }
    }
    m.insert("ResponseMetadata".into(), response_metadata(raw));
    Value::Object(m)
}

fn unknown_key(params: &IndexMap<String, String>, members: &[&str], skip: [&str; 2]) -> Result<()> {
    if let Some(bad) = params.keys().find(|k| !members.contains(&k.as_str())) {
        let valid = members
            .iter()
            .filter(|k| !skip.contains(k))
            .copied()
            .collect::<Vec<_>>()
            .join(", ");
        return err(format!(
            "Invalid parameter key provided. Parameter validation failed:\nUnknown parameter in input: \"{bad}\", must be one of: {valid}"
        ));
    }
    Ok(())
}

const SQS_SEND_MESSAGE_KEYS: [&str; 7] = [
    "QueueUrl",
    "MessageBody",
    "DelaySeconds",
    "MessageAttributes",
    "MessageSystemAttributes",
    "MessageDeduplicationId",
    "MessageGroupId",
];
const SQS_SEND_MESSAGE_OUTPUT: [&str; 5] = [
    "MD5OfMessageBody",
    "MD5OfMessageAttributes",
    "MD5OfMessageSystemAttributes",
    "MessageId",
    "SequenceNumber",
];

/// `SqsSendMessageExecutor`.
async fn send_sqs(
    r: &Remote,
    summary: &ResourceSummary,
    input: InvokeInput,
    out: &mut dyn FnMut(Out),
) -> Result<()> {
    out(Out::Info(executor_message(summary)));
    let mut params: IndexMap<String, String> = IndexMap::new();
    for (k, v) in &input.parameters {
        match k.as_str() {
            "QueueUrl" => out(Out::Warn(
                "QueueUrl is defined using the value provided for resource_id argument.".into(),
            )),
            "MessageBody" => out(Out::Warn(
                "MessageBody is defined using the value provided for either --event or --event-file options."
                    .into(),
            )),
            _ => {
                params.insert(k.clone(), v.clone());
            }
        }
    }
    unknown_key(&params, &SQS_SEND_MESSAGE_KEYS, ["QueueUrl", "MessageBody"])?;
    let delay = match params.get("DelaySeconds") {
        Some(d) => Some(d.trim().parse::<i32>().map_err(|_| {
            RemoteError(format!(
                "('Invalid value provided for parameter DelaySeconds', ValueError(\"invalid literal for int() with base 10: '{d}'\"))"
            ))
        })?),
        None => None,
    };
    let attributes = match params.get("MessageAttributes") {
        Some(v) => Some(sqs_attributes(
            &json_parameter("MessageAttributes", v)?,
            |v| {
                let mut b = sqs::types::MessageAttributeValue::builder();
                b = b.set_data_type(attr_str(v, "DataType"));
                b = b.set_string_value(attr_str(v, "StringValue"));
                b = b.set_binary_value(
                    attr_str(v, "BinaryValue")
                        .map(|s| lambda::primitives::Blob::new(s.into_bytes())),
                );
                b = b.set_string_list_values(attr_list(v, "StringListValues"));
                b = b.set_binary_list_values(attr_list(v, "BinaryListValues").map(|l| {
                    l.into_iter()
                        .map(|s| lambda::primitives::Blob::new(s.into_bytes()))
                        .collect()
                }));
                b.build().ok()
            },
        )?),
        None => None,
    };
    let system_attributes = match params.get("MessageSystemAttributes") {
        Some(v) => Some(
            sqs_attributes(&json_parameter("MessageSystemAttributes", v)?, |v| {
                let mut b = sqs::types::MessageSystemAttributeValue::builder();
                b = b.set_data_type(attr_str(v, "DataType"));
                b = b.set_string_value(attr_str(v, "StringValue"));
                b = b.set_binary_value(
                    attr_str(v, "BinaryValue")
                        .map(|s| lambda::primitives::Blob::new(s.into_bytes())),
                );
                b.build().ok()
            })?
            .into_iter()
            .map(|(k, v)| {
                (
                    sqs::types::MessageSystemAttributeNameForSends::from(k.as_str()),
                    v,
                )
            })
            .collect(),
        ),
        None => None,
    };
    let body = match input.payload_file.as_deref().or(input.payload.as_deref()) {
        Some(p) if !p.is_empty() => p.to_owned(),
        _ => "{}".to_owned(),
    };
    let resp = r
        .sqs
        .send_message()
        .queue_url(&summary.physical_id)
        .message_body(body)
        .set_delay_seconds(delay)
        .set_message_deduplication_id(params.get("MessageDeduplicationId").cloned())
        .set_message_group_id(params.get("MessageGroupId").cloned())
        .set_message_attributes(attributes)
        .set_message_system_attributes(system_attributes)
        .send()
        .await
        .map_err(|e| RemoteError(client_error("SendMessage", &e)))?;
    let value = if input.output_json {
        json_protocol_output(&r.last_raw(), &SQS_SEND_MESSAGE_OUTPUT)
    } else {
        let mut m = Map::new();
        m.insert(
            "MD5OfMessageBody".into(),
            json!(resp.md5_of_message_body().unwrap_or("")),
        );
        m.insert("MessageId".into(), json!(resp.message_id().unwrap_or("")));
        if let Some(a) = resp.md5_of_message_attributes() {
            m.insert("MD5OfMessageAttributes".into(), json!(a));
        }
        if let Some(a) = resp.md5_of_message_system_attributes() {
            m.insert("MD5OfMessageSystemAttributes".into(), json!(a));
        }
        Value::Object(m)
    };
    out(Out::Stdout(dumps_indent2(&value)));
    Ok(())
}

/// `json.loads(value)` of a JSON-valued SQS parameter, failing as
/// `InvalidResourceBotoParameterException(f"Invalid value provided for parameter {key}", err)`.
fn json_parameter(key: &str, value: &str) -> Result<Value> {
    serde_json::from_str(value).map_err(|e| {
        // `JSONDecodeError` wording for the common cases; single-line input, so
        // `char` is `column - 1`.
        let text = e.to_string();
        // Anything else (EOF while parsing, an invalid token) is "Expecting value".
        let what = if text.starts_with("key must be a string") {
            "Expecting property name enclosed in double quotes"
        } else {
            "Expecting value"
        };
        RemoteError(format!(
            "('Invalid value provided for parameter {key}', JSONDecodeError('{what}: line {} column {} (char {})'))",
            e.line(),
            e.column(),
            e.column().saturating_sub(1)
        ))
    })
}

/// A JSON map of message attributes, each converted by `f`.
fn sqs_attributes<T>(
    v: &Value,
    f: impl Fn(&Value) -> Option<T>,
) -> Result<std::collections::HashMap<String, T>> {
    let Some(m) = v.as_object() else {
        return err(format!(
            "Invalid parameter key provided. Parameter validation failed:\nInvalid type for parameter MessageAttributes, value: {}, type: <class '{}'>, valid types: <class 'dict'>",
            pyjson_repr(v),
            py_type(v)
        ));
    };
    m.iter()
        .map(|(k, v)| match f(v) {
            Some(t) => Ok((k.clone(), t)),
            None => err(format!(
                "Invalid parameter key provided. Parameter validation failed:\nMissing required parameter in MessageAttributes.{k}: \"DataType\""
            )),
        })
        .collect()
}

fn attr_str(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).map(str::to_owned)
}

fn attr_list(v: &Value, k: &str) -> Option<Vec<String>> {
    v.get(k).and_then(Value::as_array).map(|a| {
        a.iter()
            .filter_map(|x| x.as_str().map(str::to_owned))
            .collect()
    })
}

fn py_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

fn pyjson_repr(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        other => other.to_string(),
    }
}

const KINESIS_PUT_RECORD_KEYS: [&str; 8] = [
    "StreamName",
    "Data",
    "PartitionKey",
    "ExplicitHashKey",
    "SequenceNumberForOrdering",
    "StreamARN",
    "StreamId",
    "DryRun",
];

/// `KinesisPutDataExecutor`.
async fn put_kinesis(
    r: &Remote,
    summary: &ResourceSummary,
    input: InvokeInput,
    out: &mut dyn FnMut(Out),
) -> Result<()> {
    out(Out::Info(executor_message(summary)));
    let payload = convert_to_json(&input, out);
    let mut params: IndexMap<String, String> = IndexMap::new();
    for (k, v) in &input.parameters {
        match k.as_str() {
            "StreamName" => out(Out::Warn(
                "StreamName is defined using the value provided for resource_id argument.".into(),
            )),
            "Data" => out(Out::Warn(
                "Data is defined using the value provided for either --event or --event-file options."
                    .into(),
            )),
            _ => {
                params.insert(k.clone(), v.clone());
            }
        }
    }
    if !params.contains_key("PartitionKey") {
        params.insert("PartitionKey".into(), uuid4());
    }
    unknown_key(&params, &KINESIS_PUT_RECORD_KEYS, ["StreamName", "Data"])?;
    if let Some(v) = params.get("DryRun") {
        // botocore validates the string value against the boolean member.
        return err(format!(
            "Invalid parameter key provided. Parameter validation failed:\nInvalid type for parameter DryRun, value: {v}, type: <class 'str'>, valid types: <class 'bool'>"
        ));
    }
    let payload = if payload.is_empty() {
        "{}".to_owned()
    } else {
        payload
    };
    let resp = r
        .kinesis
        .put_record()
        .stream_name(&summary.physical_id)
        .data(lambda::primitives::Blob::new(payload.into_bytes()))
        .set_partition_key(params.get("PartitionKey").cloned())
        .set_explicit_hash_key(params.get("ExplicitHashKey").cloned())
        .set_sequence_number_for_ordering(params.get("SequenceNumberForOrdering").cloned())
        .set_stream_arn(params.get("StreamARN").cloned())
        .set_stream_id(params.get("StreamId").cloned())
        .send()
        .await
        .map_err(|e| RemoteError(client_error("PutRecord", &e)))?;
    let value = if input.output_json {
        json_protocol_output(
            &r.last_raw(),
            &["ShardId", "SequenceNumber", "EncryptionType"],
        )
    } else {
        json!({"ShardId": resp.shard_id(), "SequenceNumber": resp.sequence_number()})
    };
    out(Out::Stdout(dumps_indent2(&value)));
    Ok(())
}

/// `str(uuid.uuid4())`, from the clock and process id (no RNG crate here).
pub(crate) fn uuid4() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let mut x =
        nanos ^ ((std::process::id() as u128) << 64) ^ 0x9e37_79b9_7f4a_7c15_f39c_c060_5ced_c834;
    let mut bytes = [0u8; 16];
    for b in bytes.iter_mut() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = (x & 0xff) as u8;
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let h: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// `datetime.strftime("%Y-%m-%d %H:%M:%S.%f%z")` of an awsJson epoch timestamp (botocore
/// parses it with `tzlocal()`).
fn py_datetime(v: &Value) -> String {
    let secs = v.as_f64().unwrap_or(0.0);
    let whole = secs.floor() as i64;
    let micros = ((secs - whole as f64) * 1_000_000.0).round() as i64;
    let off = crate::deployer::local_offset_at(whole);
    let (y, mo, d, h, mi, s) = civil(whole + off);
    format!(
        "{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}.{micros:06}{}",
        crate::deployer::utc_offset_text(off, false)
    )
}

/// `datetime.now().strftime("%Y%m%dT%H%M%S")` (local time).
fn local_timestamp() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default();
    let (y, mo, d, h, mi, s) = civil(now + crate::deployer::local_offset_at(now));
    format!("{y:04}{mo:02}{d:02}T{h:02}{mi:02}{s:02}")
}

fn civil(t: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = t.div_euclid(86_400);
    let rem = t.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (
        if m <= 2 { y + 1 } else { y },
        m,
        d,
        (rem / 3600) as u32,
        (rem % 3600 / 60) as u32,
        (rem % 60) as u32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_chunks_keep_split_utf8_characters() {
        let text = "caf\u{e9} \u{1f600}!";
        let bytes = text.as_bytes();
        for cut in 0..=bytes.len() {
            let mut d = Utf8Chunks::default();
            let mut got = d.push(&bytes[..cut]);
            got += &d.push(&bytes[cut..]);
            got += &d.finish();
            assert_eq!(got, text, "cut at {cut}");
        }
        // One byte at a time.
        let mut d = Utf8Chunks::default();
        let got: String = bytes.iter().map(|b| d.push(&[*b])).collect();
        assert_eq!(got + &d.finish(), text);
        // Invalid bytes stay U+FFFD; a split character after them is still held back.
        let mut d = Utf8Chunks::default();
        assert_eq!(d.push(b"a\xffb\xc3"), "a\u{fffd}b");
        assert_eq!(d.push(b"\xa9"), "\u{e9}");
        // A stream that ends mid-character.
        let mut d = Utf8Chunks::default();
        assert_eq!(d.push(b"x\xe2\x82"), "x");
        assert_eq!(d.finish(), "\u{fffd}");
    }

    #[test]
    fn arn_parts_like_upstream() {
        assert_eq!(
            arn_parts("arn:aws:lambda:us-east-1:123456789012:function:Fn"),
            Some(("lambda".into(), "Fn".into()))
        );
        assert_eq!(
            arn_parts("arn:aws:s3:::bucket"),
            Some(("s3".into(), "bucket".into()))
        );
        assert_eq!(
            arn_parts("arn:aws:kinesis:us-east-1:123456789012:stream/MyStream"),
            Some(("kinesis".into(), "MyStream".into()))
        );
        assert_eq!(
            arn_parts("arn:aws:sqs:us-east-1:123456789012:my-queue"),
            Some(("sqs".into(), "my-queue".into()))
        );
        assert_eq!(
            arn_parts("arn:aws:states:us-east-1:123456789012:stateMachine:Sm"),
            Some(("states".into(), "Sm".into()))
        );
        assert_eq!(arn_parts("HelloFn"), None);
    }

    #[test]
    fn civil_dates() {
        assert_eq!(civil(1_714_979_289), (2024, 5, 6, 7, 8, 9));
        assert_eq!(
            py_datetime(&json!(1_714_979_289.5)),
            "2024-05-06 07:08:09.500000+0000"
        );
    }

    #[test]
    fn log_result_reference_format() {
        let b64 = base64::engine::general_purpose::STANDARD
            .encode(r#"{"logGroup": "/aws/lambda/f", "logStreamName": "s"}"#);
        assert_eq!(
            process_log_result(&b64),
            "Function logs are available in CloudWatch Logs:\nLog Group: /aws/lambda/f\nLog Stream: s\n\n"
        );
    }
}
