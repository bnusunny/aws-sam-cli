//! `sam logs`: resource resolution (`ResourcePhysicalIdResolver`, `get_resource_summaries`),
//! log group discovery (`LogGroupProvider`), the CloudWatch puller (`CWLogPuller`) and its
//! console / JSON consumers (`cw_log_formatters`, `CWConsoleEventConsumer`).

use std::future::Future;
use std::pin::Pin;

use indexmap::IndexMap;
use serde_json::{Map, Value};

use super::pyfmt::{fg, py_json, py_json_indent, timestamp_to_iso, underline};
use super::{sdk_err, xray, Clients, ObsError, Output, PullState, Puller, Sink};

pub const AWS_LAMBDA_FUNCTION: &str = "AWS::Lambda::Function";
pub const AWS_APIGATEWAY_RESTAPI: &str = "AWS::ApiGateway::RestApi";
pub const AWS_APIGATEWAY_V2_API: &str = "AWS::ApiGatewayV2::Api";
pub const AWS_STEPFUNCTIONS_STATEMACHINE: &str = "AWS::StepFunctions::StateMachine";
pub const AWS_CLOUDFORMATION_STACK: &str = "AWS::CloudFormation::Stack";

/// `ResourcePhysicalIdResolver.DEFAULT_SUPPORTED_RESOURCES`.
pub const SUPPORTED_RESOURCES: &[&str] = &[
    AWS_LAMBDA_FUNCTION,
    AWS_APIGATEWAY_RESTAPI,
    AWS_APIGATEWAY_V2_API,
    AWS_STEPFUNCTIONS_STATEMACHINE,
];

/// `CloudFormationResourceSummary`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceSummary {
    pub resource_type: String,
    pub logical_id: String,
    /// `None` while the resource has no physical id yet; upstream formats it as `None`.
    pub physical_id: Option<String>,
}

impl ResourceSummary {
    /// The physical id as upstream's f-strings show it (`None` when there is none).
    pub fn physical_text(&self) -> &str {
        self.physical_id.as_deref().unwrap_or("None")
    }
}

type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// `get_resource_summaries`: the stack's resources (nested stacks flattened as
/// `Parent/Child` keys), keeping only `types` when given.
pub fn resource_summaries<'a>(
    c: &'a Clients,
    stack_name: &'a str,
    types: Option<&'a [&'a str]>,
    prefix: Option<String>,
) -> BoxFut<'a, Result<IndexMap<String, ResourceSummary>, ObsError>> {
    Box::pin(async move {
        let mut all = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let out = c
                .cloudformation
                .list_stack_resources()
                .stack_name(stack_name)
                .set_next_token(token.clone())
                .send()
                .await
                .map_err(sdk_err("ListStackResources"))?;
            for s in out.stack_resource_summaries() {
                all.push(ResourceSummary {
                    resource_type: s.resource_type().unwrap_or_default().to_owned(),
                    logical_id: s.logical_resource_id().unwrap_or_default().to_owned(),
                    physical_id: s.physical_resource_id().map(str::to_owned),
                });
            }
            token = out.next_token().map(str::to_owned);
            if token.is_none() {
                break;
            }
        }
        let mut res = IndexMap::new();
        for r in all {
            if r.resource_type == AWS_CLOUDFORMATION_STACK {
                let p = match &prefix {
                    Some(p) => format!("{p}/{}", r.logical_id),
                    None => r.logical_id.clone(),
                };
                let nested = resource_summaries(c, r.physical_text(), types, Some(p)).await?;
                res.extend(nested);
            }
            if types.is_some_and(|t| !t.contains(&r.resource_type.as_str())) {
                continue;
            }
            let key = match &prefix {
                Some(p) => format!("{p}/{}", r.logical_id),
                None => r.logical_id.clone(),
            };
            res.insert(key, r);
        }
        Ok(res)
    })
}

/// `LogGroupProvider.for_resource`.
pub async fn log_group_for(
    c: &Clients,
    r: &ResourceSummary,
    sink: &mut dyn Sink,
) -> Result<Option<String>, ObsError> {
    let name = r.physical_text();
    Ok(match r.resource_type.as_str() {
        AWS_LAMBDA_FUNCTION => {
            // Without a physical id botocore refuses `FunctionName=None` before sending, and
            // upstream falls back to `/aws/lambda/None`.
            let configured = match &r.physical_id {
                Some(id) => c
                    .lambda
                    .get_function_configuration()
                    .function_name(id)
                    .send()
                    .await
                    .ok(),
                None => None,
            }
            .and_then(|o| {
                o.logging_config()
                    .and_then(|l| l.log_group())
                    .map(str::to_owned)
            })
            .filter(|g| !g.is_empty());
            Some(configured.unwrap_or_else(|| format!("/aws/lambda/{name}")))
        }
        AWS_APIGATEWAY_RESTAPI => Some(format!("API-Gateway-Execution-Logs_{name}/Prod")),
        AWS_APIGATEWAY_V2_API => {
            let stage = c
                .apigatewayv2
                .get_stage()
                .api_id(name)
                .stage_name("$default")
                .send()
                .await
                .map_err(sdk_err("GetStage"))?;
            match stage.access_log_settings() {
                Some(s) => Some(
                    s.destination_arn()
                        .unwrap_or_default()
                        .rsplit(':')
                        .next()
                        .unwrap_or_default()
                        .to_owned(),
                ),
                None => {
                    sink.warn(&format!(
                        "Access logging is disabled for HTTP API ID ({name})"
                    ));
                    None
                }
            }
        }
        AWS_STEPFUNCTIONS_STATEMACHINE => {
            let sm = c
                .sfn
                .describe_state_machine()
                .state_machine_arn(name)
                .send()
                .await
                .map_err(sdk_err("DescribeStateMachine"))?;
            let dests = sm
                .logging_configuration()
                .map(|l| l.destinations().to_vec())
                .unwrap_or_default();
            for d in dests {
                let Some(arn) = d
                    .cloud_watch_logs_log_group()
                    .and_then(|g| g.log_group_arn())
                else {
                    continue;
                };
                if arn.is_empty() {
                    continue;
                }
                let parts: Vec<&str> = arn.split(':').collect();
                if parts.len() > 6 {
                    return Ok(Some(parts[6].to_owned()));
                }
                sink.warn(&format!(
                    "Invalid Logging configuration for StepFunction {name}. Expected ARN but got {arn}, please check your template that you are using ARN of the Cloudwatch LogGroup"
                ));
            }
            sink.warn(&format!(
                "Logging is not configured for StepFunctions ({name})"
            ));
            None
        }
        _ => None,
    })
}

/// What `sam logs` was asked for.
#[derive(Debug, Clone)]
pub struct LogsOptions {
    pub names: Vec<String>,
    pub stack_name: Option<String>,
    pub filter: Option<String>,
    pub include_traces: bool,
    pub start_ms: Option<i64>,
    pub end_ms: i64,
    pub cw_log_groups: Vec<String>,
    pub output: Output,
}

/// `ResourcePhysicalIdResolver.get_resource_information`.
async fn resource_information(
    c: &Clients,
    o: &LogsOptions,
    sink: &mut dyn Sink,
) -> Result<Vec<ResourceSummary>, ObsError> {
    let stack = o.stack_name.as_deref().unwrap_or_default();
    if !o.names.is_empty() {
        let all = resource_summaries(c, stack, Some(SUPPORTED_RESOURCES), None).await?;
        let mut out = Vec::new();
        let mut seen: Vec<&str> = Vec::new();
        // upstream iterates a `set` of the names (hash order); the given order here.
        for n in &o.names {
            if seen.contains(&n.as_str()) {
                continue;
            }
            seen.push(n);
            match all.get(n) {
                Some(r) => out.push(r.clone()),
                None => sink.warn(&format!(
                    "Resource name ({n}) does not exist. Available resource names: {}",
                    all.keys().cloned().collect::<Vec<_>>().join(", ")
                )),
            }
        }
        return Ok(out);
    }
    if o.cw_log_groups.is_empty() {
        let all = resource_summaries(c, stack, Some(SUPPORTED_RESOURCES), None).await?;
        return Ok(all.into_values().collect());
    }
    Ok(Vec::new())
}

/// `generate_puller`: one CloudWatch puller per resource with a log group, one per
/// `--cw-log-group` (checked with `DescribeLogStreams`), plus the X-Ray pullers for
/// `--include-traces`.
pub async fn pullers(
    c: &Clients,
    o: &LogsOptions,
    sink: &mut dyn Sink,
) -> Result<Vec<Puller>, ObsError> {
    let resources = resource_information(c, o, sink).await?;
    let mut pullers = Vec::new();
    let cw = |group: String| {
        Puller::Cw(CwPuller {
            group,
            filter: o.filter.clone(),
            output: o.output,
            state: PullState::default(),
        })
    };
    for r in &resources {
        if let Some(group) = log_group_for(c, r, sink).await? {
            pullers.push(cw(group));
        }
    }
    for g in &o.cw_log_groups {
        let r = c
            .logs
            .describe_log_streams()
            .log_group_name(g)
            .limit(1)
            .send()
            .await;
        match r {
            Err(e @ aws_sdk_cloudwatchlogs::error::SdkError::ServiceError(_)) => {
                if sdk_err("DescribeLogStreams")(e).code() == Some("ResourceNotFoundException") {
                    sink.warn(&format!("CloudWatch log group name ({g}) does not exist."));
                }
            }
            Err(e) => return Err(sdk_err("DescribeLogStreams")(e)),
            Ok(_) => {}
        }
        pullers.push(cw(g.clone()));
    }
    if o.include_traces {
        pullers.extend(xray::trace_pullers(o.output));
    }
    if pullers.is_empty() {
        return Err(ObsError::User(
            "No valid resources find to pull information".into(),
        ));
    }
    Ok(pullers)
}

/// `do_cli` from resource resolution on, without `--tail`: `load_time_period` on each
/// puller.
pub async fn run(c: &Clients, o: &LogsOptions, sink: &mut dyn Sink) -> Result<(), ObsError> {
    let mut ps = pullers(c, o, sink).await?;
    for p in &mut ps {
        p.load_time_period(c, o.start_ms, Some(o.end_ms), sink)
            .await?;
    }
    Ok(())
}

/// `CWLogPuller`.
#[derive(Debug, Clone)]
pub struct CwPuller {
    pub group: String,
    pub filter: Option<String>,
    pub output: Output,
    pub state: PullState,
}

impl CwPuller {
    /// `CWLogPuller.load_time_period`.
    pub async fn load_time_period(
        &mut self,
        c: &Clients,
        start_ms: Option<i64>,
        end_ms: Option<i64>,
        sink: &mut dyn Sink,
    ) -> Result<(), ObsError> {
        let mut token: Option<String> = None;
        loop {
            #[allow(deprecated)]
            let req = c
                .logs
                .filter_log_events()
                .log_group_name(&self.group)
                .interleaved(true)
                .set_start_time(start_ms)
                .set_end_time(end_ms)
                .set_filter_pattern(self.filter.clone().filter(|f| !f.is_empty()))
                .set_next_token(token.clone());
            let out = match req.send().await {
                Ok(out) => out,
                Err(e) => {
                    let e = sdk_err("FilterLogEvents")(e);
                    if e.code() == Some("ResourceNotFoundException") {
                        break;
                    }
                    return Err(e);
                }
            };
            for ev in out.events() {
                let mut m = Map::new();
                if let Some(v) = ev.log_stream_name() {
                    m.insert("logStreamName".into(), v.into());
                }
                if let Some(v) = ev.timestamp() {
                    m.insert("timestamp".into(), v.into());
                }
                if let Some(v) = ev.message() {
                    m.insert("message".into(), v.into());
                }
                if let Some(v) = ev.ingestion_time() {
                    m.insert("ingestionTime".into(), v.into());
                }
                if let Some(v) = ev.event_id() {
                    m.insert("eventId".into(), v.into());
                }
                self.state.had_data = true;
                self.state.latest = self.state.latest.max(ev.timestamp().unwrap_or(0));
                let event = Value::Object(m);
                match self.output {
                    Output::Json => sink.echo(&format!("{}\n", py_json(&event))),
                    Output::Text => sink.echo(&format_text(&event, self.filter.as_deref())),
                }
            }
            token = out.next_token().map(str::to_owned);
            if token.is_none() {
                break;
            }
        }
        Ok(())
    }
}

const NODEJS_CRASH_MESSAGE: &str = "Process exited before completing request";
const TIMEOUT_MSG: &str = "Task timed out";

/// `generate_text_consumer`'s mapper chain on one event (`CWColorizeErrorsFormatter`,
/// `CWJsonFormatter`, `CWKeywordHighlighterFormatter`, `CWPrettyPrintFormatter`,
/// `CWAddNewLineIfItDoesntExist`), styled as `Colored()` styles it.
pub fn format_text(event: &Value, keyword: Option<&str>) -> String {
    let mut msg = event["message"].as_str().unwrap_or_default().to_owned();
    if msg.contains(NODEJS_CRASH_MESSAGE) || msg.contains(TIMEOUT_MSG) {
        msg = fg(&msg, "red");
    }
    if msg.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(&msg) {
            msg = py_json_indent(&v);
        }
    }
    if let Some(k) = keyword.filter(|k| !k.is_empty()) {
        msg = msg.replace(k, &underline(k));
    }
    let ts = event["timestamp"].as_i64().unwrap_or(0);
    let stream = event["logStreamName"].as_str().unwrap_or_default();
    let mut out = format!(
        "{} {} {msg}",
        fg(stream, "cyan"),
        fg(&timestamp_to_iso(ts), "yellow")
    );
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::pyfmt::strip_ansi;
    use serde_json::json;

    #[test]
    fn text_format_like_upstream() {
        let e = json!({"logStreamName": "s", "timestamp": 1704067201000i64, "message": "Task timed out\n"});
        // red wraps the trailing newline, so one more is added.
        assert_eq!(
            strip_ansi(&format_text(&e, None)),
            "s 2024-01-01T00:00:01+00:00 Task timed out\n\n"
        );
        let e = json!({"logStreamName": "s", "timestamp": 0, "message": "{\"a\": 1}"});
        assert_eq!(
            strip_ansi(&format_text(&e, Some("a"))),
            "s 1970-01-01T00:00:00+00:00 {\n  \"a\": 1\n}\n"
        );
    }
}
