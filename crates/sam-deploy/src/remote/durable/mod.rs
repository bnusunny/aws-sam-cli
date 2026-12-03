//! `sam remote callback` / `sam remote execution` over the Lambda durable-execution API (r7):
//! upstream `samcli/lib/clients/lambda_client.py` (`DurableFunctionsClient`) and
//! `samcli/lib/utils/durable_formatters.py` ([`format`](mod@format)).
//!
//! Responses are turned into the dict botocore would parse ([`Value`] objects whose keys
//! follow the botocore `lambda/2015-03-31` model's member order, timestamps as Python's
//! `str(datetime)`), so the formatters work on the same data the upstream ones do.

pub mod format;

use aws_sdk_lambda as lambda;
use aws_sdk_lambda::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_lambda::primitives::{Blob, DateTime};
use aws_sdk_lambda::types::{
    ErrorObject, Event, EventError, EventInput, EventResult, RetryDetails,
};
use serde_json::{json, Map, Value};

use sam_common::aws::AwsError;

/// A failed durable-execution call: the botocore operation name and the error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DurableError {
    pub operation: &'static str,
    pub error: AwsError,
}

impl DurableError {
    /// `str(ex)` of what upstream raises: botocore `ClientError` text.
    pub fn message(&self) -> String {
        crate::error::client_error(self.operation, &self.error)
    }

    pub fn code(&self) -> Option<&str> {
        crate::error::error_code(&self.error)
    }
}

pub type DurableResult<T> = std::result::Result<T, DurableError>;

/// SDK error -> botocore wording (service code/message; credentials; anything else the
/// SDK's own text).
fn sdk_err<E, R>(operation: &'static str) -> impl FnOnce(SdkError<E, R>) -> DurableError
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
    R: std::fmt::Debug + Send + Sync + 'static,
{
    move |e| {
        let error = match &e {
            SdkError::ServiceError(_) => AwsError::Service {
                code: e.code().unwrap_or("Unknown").to_string(),
                message: e
                    .message()
                    .map(str::to_string)
                    .unwrap_or_else(|| lambda::error::DisplayErrorContext(&e).to_string()),
            },
            _ if credentials_not_loaded(&e) => {
                AwsError::Client("Unable to locate credentials".into())
            }
            _ => AwsError::Client(lambda::error::DisplayErrorContext(&e).to_string()),
        };
        DurableError { operation, error }
    }
}

fn credentials_not_loaded(e: &(dyn std::error::Error + 'static)) -> bool {
    use aws_credential_types::provider::error::CredentialsError;
    let mut cur = Some(e);
    while let Some(err) = cur {
        if matches!(
            err.downcast_ref::<CredentialsError>(),
            Some(CredentialsError::CredentialsNotLoaded(_))
        ) {
            return true;
        }
        cur = err.source();
    }
    false
}

/// The `ErrorObject` fields upstream sends (each only when non-empty).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ErrorFields {
    pub error_message: Option<String>,
    pub error_type: Option<String>,
    pub error_data: Option<String>,
    pub stack_trace: Vec<String>,
}

impl ErrorFields {
    fn non_empty(s: &Option<String>) -> Option<String> {
        s.clone().filter(|s| !s.is_empty())
    }

    /// Any field given (`if error_message or error_type or error_data or stack_trace`).
    pub fn any(&self) -> bool {
        Self::non_empty(&self.error_message).is_some()
            || Self::non_empty(&self.error_type).is_some()
            || Self::non_empty(&self.error_data).is_some()
            || !self.stack_trace.is_empty()
    }

    fn to_sdk(&self) -> ErrorObject {
        ErrorObject::builder()
            .set_error_message(Self::non_empty(&self.error_message))
            .set_error_type(Self::non_empty(&self.error_type))
            .set_error_data(Self::non_empty(&self.error_data))
            .set_stack_trace((!self.stack_trace.is_empty()).then(|| self.stack_trace.clone()))
            .build()
    }
}

/// `GetDurableExecution`'s response as botocore parses it, with the start/end instants
/// (µs since the epoch) for the summary's duration.
#[derive(Debug, Clone, PartialEq)]
pub struct ExecutionDetails {
    pub value: Value,
    pub start_micros: Option<i64>,
    pub end_micros: Option<i64>,
}

/// `DurableFunctionsClient` over an SDK Lambda client.
pub struct DurableClient {
    client: lambda::Client,
}

impl DurableClient {
    pub fn new(client: lambda::Client) -> Self {
        DurableClient { client }
    }

    pub fn from_config(config: &aws_config::SdkConfig) -> Self {
        Self::new(lambda::Client::new(config))
    }

    /// `send_callback_success`: `Result` is sent only when non-empty.
    pub async fn send_callback_success(
        &self,
        callback_id: &str,
        result: Option<&str>,
    ) -> DurableResult<()> {
        self.client
            .send_durable_execution_callback_success()
            .callback_id(callback_id)
            .set_result(
                result
                    .filter(|r| !r.is_empty())
                    .map(|r| Blob::new(r.as_bytes().to_vec())),
            )
            .send()
            .await
            .map_err(sdk_err("SendDurableExecutionCallbackSuccess"))?;
        Ok(())
    }

    /// `send_callback_failure`: the `Error` object is always sent (possibly `{}`).
    pub async fn send_callback_failure(
        &self,
        callback_id: &str,
        error: &ErrorFields,
    ) -> DurableResult<()> {
        self.client
            .send_durable_execution_callback_failure()
            .callback_id(callback_id)
            .error(error.to_sdk())
            .send()
            .await
            .map_err(sdk_err("SendDurableExecutionCallbackFailure"))?;
        Ok(())
    }

    pub async fn send_callback_heartbeat(&self, callback_id: &str) -> DurableResult<()> {
        self.client
            .send_durable_execution_callback_heartbeat()
            .callback_id(callback_id)
            .send()
            .await
            .map_err(sdk_err("SendDurableExecutionCallbackHeartbeat"))?;
        Ok(())
    }

    pub async fn get_durable_execution(&self, arn: &str) -> DurableResult<ExecutionDetails> {
        let o = self
            .client
            .get_durable_execution()
            .durable_execution_arn(arn)
            .send()
            .await
            .map_err(sdk_err("GetDurableExecution"))?;
        let mut m = Map::new();
        m.insert("DurableExecutionArn".into(), json!(o.durable_execution_arn));
        m.insert(
            "DurableExecutionName".into(),
            json!(o.durable_execution_name),
        );
        m.insert("FunctionArn".into(), json!(o.function_arn));
        put(
            &mut m,
            "InputPayload",
            o.input_payload.as_deref().map(str_v),
        );
        put(&mut m, "Result", o.result.as_deref().map(str_v));
        put(&mut m, "Error", o.error.as_ref().map(error_object));
        m.insert("StartTimestamp".into(), ts(&o.start_timestamp));
        m.insert("Status".into(), json!(o.status.as_str()));
        put(&mut m, "EndTimestamp", o.end_timestamp.as_ref().map(ts));
        put(&mut m, "Version", o.version.as_deref().map(str_v));
        put(
            &mut m,
            "TraceHeader",
            o.trace_header.as_ref().map(|t| {
                let mut h = Map::new();
                put(
                    &mut h,
                    "XAmznTraceId",
                    t.x_amzn_trace_id.as_deref().map(str_v),
                );
                Value::Object(h)
            }),
        );
        put(
            &mut m,
            "ExecutionDataIncluded",
            o.execution_data_included.map(Value::Bool),
        );
        put(
            &mut m,
            "DurableConfig",
            o.durable_config.as_ref().map(|c| {
                let mut d = Map::new();
                put(&mut d, "KMSKeyArn", c.kms_key_arn.as_deref().map(str_v));
                put(
                    &mut d,
                    "RetentionPeriodInDays",
                    c.retention_period_in_days.map(int),
                );
                put(&mut d, "ExecutionTimeout", c.execution_timeout.map(int));
                Value::Object(d)
            }),
        );
        Ok(ExecutionDetails {
            value: Value::Object(m),
            start_micros: Some(micros(&o.start_timestamp)),
            end_micros: o.end_timestamp.as_ref().map(micros),
        })
    }

    /// `get_durable_execution_history(arn, include_execution_data=True)`: one page.
    pub async fn get_durable_execution_history(&self, arn: &str) -> DurableResult<Value> {
        let o = self
            .client
            .get_durable_execution_history()
            .durable_execution_arn(arn)
            .include_execution_data(true)
            .send()
            .await
            .map_err(sdk_err("GetDurableExecutionHistory"))?;
        let mut m = Map::new();
        m.insert(
            "Events".into(),
            Value::Array(o.events.iter().map(event).collect()),
        );
        put(&mut m, "NextMarker", o.next_marker.as_deref().map(str_v));
        Ok(Value::Object(m))
    }

    /// `stop_durable_execution`: `Error` only when any field is given.
    pub async fn stop_durable_execution(
        &self,
        arn: &str,
        error: &ErrorFields,
    ) -> DurableResult<()> {
        self.client
            .stop_durable_execution()
            .durable_execution_arn(arn)
            .set_error(error.any().then(|| error.to_sdk()))
            .send()
            .await
            .map_err(sdk_err("StopDurableExecution"))?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------
// SDK shapes -> botocore dicts (model member order; absent members left out).

fn put(m: &mut Map<String, Value>, k: &str, v: Option<Value>) {
    if let Some(v) = v {
        m.insert(k.into(), v);
    }
}

fn str_v(s: &str) -> Value {
    Value::String(s.to_owned())
}

fn int(i: i32) -> Value {
    json!(i)
}

/// µs since the epoch, rounded as `datetime.fromtimestamp` rounds (half to even).
fn micros(d: &DateTime) -> i64 {
    let nanos = d.subsec_nanos() as i64;
    let (q, r) = (nanos / 1000, nanos % 1000);
    let us = if r > 500 || (r == 500 && q % 2 == 1) {
        q + 1
    } else {
        q
    };
    d.secs() * 1_000_000 + us
}

/// `str(datetime)` of a botocore timestamp (`datetime.fromtimestamp(v, tzlocal())`):
/// `YYYY-MM-DD HH:MM:SS[.ffffff]+HH:MM` in local time.
fn ts(d: &DateTime) -> Value {
    let (local, off) = crate::deployer::to_local_micros(micros(d));
    let (y, mo, da, h, mi, s, us) = crate::deployer::civil(local);
    let frac = if us == 0 {
        String::new()
    } else {
        format!(".{us:06}")
    };
    Value::String(format!(
        "{y:04}-{mo:02}-{da:02} {h:02}:{mi:02}:{s:02}{frac}{}",
        crate::deployer::utc_offset_text(off, true)
    ))
}

fn error_object(e: &ErrorObject) -> Value {
    let mut m = Map::new();
    put(
        &mut m,
        "ErrorMessage",
        e.error_message.as_deref().map(str_v),
    );
    put(&mut m, "ErrorType", e.error_type.as_deref().map(str_v));
    put(&mut m, "ErrorData", e.error_data.as_deref().map(str_v));
    put(
        &mut m,
        "StackTrace",
        e.stack_trace
            .as_ref()
            .map(|s| Value::Array(s.iter().map(|x| str_v(x)).collect())),
    );
    Value::Object(m)
}

fn event_input(i: &EventInput) -> Value {
    let mut m = Map::new();
    put(&mut m, "Payload", i.payload.as_deref().map(str_v));
    put(&mut m, "Truncated", i.truncated.map(Value::Bool));
    Value::Object(m)
}

fn event_result(r: &EventResult) -> Value {
    let mut m = Map::new();
    put(&mut m, "Payload", r.payload.as_deref().map(str_v));
    put(&mut m, "Truncated", r.truncated.map(Value::Bool));
    Value::Object(m)
}

fn event_error(e: &EventError) -> Value {
    let mut m = Map::new();
    put(&mut m, "Payload", e.payload.as_ref().map(error_object));
    put(&mut m, "Truncated", e.truncated.map(Value::Bool));
    Value::Object(m)
}

fn retry(r: &RetryDetails) -> Value {
    let mut m = Map::new();
    m.insert("CurrentAttempt".into(), int(r.current_attempt));
    put(
        &mut m,
        "NextAttemptDelaySeconds",
        r.next_attempt_delay_seconds.map(int),
    );
    Value::Object(m)
}

fn obj(pairs: Vec<(&str, Option<Value>)>) -> Value {
    let mut m = Map::new();
    for (k, v) in pairs {
        put(&mut m, k, v);
    }
    Value::Object(m)
}

/// `{"Result": EventResult}` details.
fn result_details(r: &Option<EventResult>) -> Value {
    obj(vec![("Result", r.as_ref().map(event_result))])
}

/// `{"Error": EventError}` details.
fn error_details(e: &Option<EventError>) -> Value {
    obj(vec![("Error", e.as_ref().map(event_error))])
}

fn event(e: &Event) -> Value {
    let mut m = Map::new();
    put(
        &mut m,
        "EventType",
        e.event_type.as_ref().map(|t| str_v(t.as_str())),
    );
    put(&mut m, "SubType", e.sub_type.as_deref().map(str_v));
    m.insert("EventId".into(), int(e.event_id));
    put(&mut m, "Id", e.id.as_deref().map(str_v));
    put(&mut m, "Name", e.name.as_deref().map(str_v));
    put(&mut m, "EventTimestamp", e.event_timestamp.as_ref().map(ts));
    put(&mut m, "ParentId", e.parent_id.as_deref().map(str_v));
    put(
        &mut m,
        "ExecutionStartedDetails",
        e.execution_started_details.as_ref().map(|d| {
            obj(vec![
                ("Input", d.input.as_ref().map(event_input)),
                ("ExecutionTimeout", Some(int(d.execution_timeout))),
            ])
        }),
    );
    put(
        &mut m,
        "ExecutionSucceededDetails",
        e.execution_succeeded_details
            .as_ref()
            .map(|d| result_details(&d.result)),
    );
    put(
        &mut m,
        "ExecutionFailedDetails",
        e.execution_failed_details
            .as_ref()
            .map(|d| error_details(&d.error)),
    );
    put(
        &mut m,
        "ExecutionTimedOutDetails",
        e.execution_timed_out_details
            .as_ref()
            .map(|d| error_details(&d.error)),
    );
    put(
        &mut m,
        "ExecutionStoppedDetails",
        e.execution_stopped_details
            .as_ref()
            .map(|d| error_details(&d.error)),
    );
    put(
        &mut m,
        "ContextStartedDetails",
        e.context_started_details.as_ref().map(|_| json!({})),
    );
    put(
        &mut m,
        "ContextSucceededDetails",
        e.context_succeeded_details
            .as_ref()
            .map(|d| result_details(&d.result)),
    );
    put(
        &mut m,
        "ContextFailedDetails",
        e.context_failed_details
            .as_ref()
            .map(|d| error_details(&d.error)),
    );
    put(
        &mut m,
        "WaitStartedDetails",
        e.wait_started_details.as_ref().map(|d| {
            obj(vec![
                ("Duration", Some(int(d.duration))),
                (
                    "ScheduledEndTimestamp",
                    Some(ts(&d.scheduled_end_timestamp)),
                ),
            ])
        }),
    );
    put(
        &mut m,
        "WaitSucceededDetails",
        e.wait_succeeded_details
            .as_ref()
            .map(|d| obj(vec![("Duration", d.duration.map(int))])),
    );
    put(
        &mut m,
        "WaitCancelledDetails",
        e.wait_cancelled_details
            .as_ref()
            .map(|d| error_details(&d.error)),
    );
    put(
        &mut m,
        "StepStartedDetails",
        e.step_started_details.as_ref().map(|_| json!({})),
    );
    put(
        &mut m,
        "StepSucceededDetails",
        e.step_succeeded_details.as_ref().map(|d| {
            obj(vec![
                ("Result", d.result.as_ref().map(event_result)),
                ("RetryDetails", d.retry_details.as_ref().map(retry)),
            ])
        }),
    );
    put(
        &mut m,
        "StepFailedDetails",
        e.step_failed_details.as_ref().map(|d| {
            obj(vec![
                ("Error", d.error.as_ref().map(event_error)),
                ("RetryDetails", d.retry_details.as_ref().map(retry)),
            ])
        }),
    );
    put(
        &mut m,
        "ChainedInvokeStartedDetails",
        e.chained_invoke_started_details.as_ref().map(|d| {
            obj(vec![
                ("FunctionName", Some(str_v(&d.function_name))),
                ("TenantId", d.tenant_id.as_deref().map(str_v)),
                ("Input", d.input.as_ref().map(event_input)),
                ("ExecutedVersion", d.executed_version.as_deref().map(str_v)),
                (
                    "DurableExecutionArn",
                    d.durable_execution_arn.as_deref().map(str_v),
                ),
            ])
        }),
    );
    put(
        &mut m,
        "ChainedInvokeSucceededDetails",
        e.chained_invoke_succeeded_details
            .as_ref()
            .map(|d| result_details(&d.result)),
    );
    put(
        &mut m,
        "ChainedInvokeFailedDetails",
        e.chained_invoke_failed_details
            .as_ref()
            .map(|d| error_details(&d.error)),
    );
    put(
        &mut m,
        "ChainedInvokeTimedOutDetails",
        e.chained_invoke_timed_out_details
            .as_ref()
            .map(|d| error_details(&d.error)),
    );
    put(
        &mut m,
        "ChainedInvokeStoppedDetails",
        e.chained_invoke_stopped_details
            .as_ref()
            .map(|d| error_details(&d.error)),
    );
    put(
        &mut m,
        "CallbackStartedDetails",
        e.callback_started_details.as_ref().map(|d| {
            obj(vec![
                ("CallbackId", Some(str_v(&d.callback_id))),
                ("HeartbeatTimeout", d.heartbeat_timeout.map(int)),
                ("Timeout", d.timeout.map(int)),
            ])
        }),
    );
    put(
        &mut m,
        "CallbackSucceededDetails",
        e.callback_succeeded_details
            .as_ref()
            .map(|d| result_details(&d.result)),
    );
    put(
        &mut m,
        "CallbackFailedDetails",
        e.callback_failed_details
            .as_ref()
            .map(|d| error_details(&d.error)),
    );
    put(
        &mut m,
        "CallbackTimedOutDetails",
        e.callback_timed_out_details
            .as_ref()
            .map(|d| error_details(&d.error)),
    );
    put(
        &mut m,
        "InvocationCompletedDetails",
        e.invocation_completed_details.as_ref().map(|d| {
            obj(vec![
                ("StartTimestamp", Some(ts(&d.start_timestamp))),
                ("EndTimestamp", Some(ts(&d.end_timestamp))),
                ("RequestId", Some(str_v(&d.request_id))),
                ("Error", d.error.as_ref().map(event_error)),
            ])
        }),
    );
    Value::Object(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_are_python_str_datetime() {
        assert_eq!(
            ts(&DateTime::from_secs(1_735_732_800)),
            json!("2025-01-01 12:00:00+00:00")
        );
        assert_eq!(
            ts(&DateTime::from_secs_f64(1_735_732_841.5)),
            json!("2025-01-01 12:00:41.500000+00:00")
        );
    }

    #[test]
    fn error_fields_send_only_non_empty_members() {
        let f = ErrorFields {
            error_message: Some(String::new()),
            error_type: Some("T".into()),
            ..Default::default()
        };
        assert!(f.any());
        let e = f.to_sdk();
        assert_eq!(e.error_message, None);
        assert_eq!(e.error_type.as_deref(), Some("T"));
        assert!(!ErrorFields::default().any());
    }
}
