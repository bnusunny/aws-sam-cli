//! `samcli/lib/deploy/deployer.py`: change sets, event streaming, waiters and output
//! tables. Waiters are botocore's `cloudformation` waiters (`waiters-2.json`) re-done as
//! polling loops over the same calls, with botocore's failure messages.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use sam_common::aws::cloudformation::{
    CloudFormationApi, CreateChangeSetInput, CreateChangeSetOutput, DeploymentConfig,
    ExecuteChangeSetInput, Parameter, StackEvent, StackOutput, Tag,
};
use sam_common::aws::AwsError;

use crate::archive;
use crate::deploy::py_json;
use crate::error::{client_error, error_code, DeployError, Result};
use crate::paths::parse_s3_url;
use crate::table::{pad, Layout, WrapOptions, MIN_OFFSET};
use crate::uploaders::{object_name, S3Uploader};
use sam_common::console::Console;

/// Wall clock (UTC microseconds) and the local UTC offset, injectable for tests.
pub trait Clock: Send + Sync {
    fn now_micros(&self) -> i64;
    /// Seconds east of UTC for `datetime.now()` (local time).
    fn local_offset_secs(&self) -> i64 {
        0
    }
}

/// The system clock, with the local offset of `TZ` / `/etc/localtime`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_micros(&self) -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_micros() as i64)
            .unwrap_or(0)
    }
    fn local_offset_secs(&self) -> i64 {
        local_offset_at(self.now_micros().div_euclid(1_000_000))
    }
}

/// Seconds east of UTC of local time at the Unix time `utc_secs`: `TZ`, else
/// `/etc/localtime` (what glibc `localtime`, `datetime.fromtimestamp` and dateutil
/// `tzlocal()` use).
pub fn local_offset_at(utc_secs: i64) -> i64 {
    use chrono::{Offset, TimeZone};
    chrono::Local
        .timestamp_opt(utc_secs, 0)
        .earliest()
        .map_or(0, |d| i64::from(d.offset().fix().local_minus_utc()))
}

/// A UTC offset as Python prints it: `+09:00` (`str(datetime)`, `colon`) or `+0900`
/// (`%z`).
pub fn utc_offset_text(offset_secs: i64, colon: bool) -> String {
    let sign = if offset_secs < 0 { '-' } else { '+' };
    let m = offset_secs.abs() / 60;
    let sep = if colon { ":" } else { "" };
    format!("{sign}{:02}{sep}{:02}", m / 60, m % 60)
}

/// µs since the epoch shifted to local wall-clock time, and the offset used.
pub fn to_local_micros(utc_micros: i64) -> (i64, i64) {
    let off = local_offset_at(utc_micros.div_euclid(1_000_000));
    (utc_micros + off * 1_000_000, off)
}

/// A fixed clock.
#[derive(Debug, Clone, Copy)]
pub struct FixedClock(pub i64);

impl Clock for FixedClock {
    fn now_micros(&self) -> i64 {
        self.0
    }
}

/// `(year, month, day, hour, minute, second, micros)` of a Unix timestamp in µs.
pub fn civil(micros: i64) -> (i64, u32, u32, u32, u32, u32, u32) {
    let secs = micros.div_euclid(1_000_000);
    let us = micros.rem_euclid(1_000_000) as u32;
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (
        y,
        m,
        d,
        (sod / 3600) as u32,
        (sod % 3600 / 60) as u32,
        (sod % 60) as u32,
        us,
    )
}

/// `datetime.isoformat()` of an aware UTC datetime: `2024-01-02T03:04:05[.ffffff]+00:00`.
pub fn isoformat_utc(micros: i64) -> String {
    let (y, mo, d, h, mi, s, us) = civil(micros);
    let frac = if us == 0 {
        String::new()
    } else {
        format!(".{us:06}")
    };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}{frac}+00:00")
}

/// `strftime("%Y-%m-%d %H:%M:%S")`.
pub fn strftime(micros: i64) -> String {
    let (y, mo, d, h, mi, s, _) = civil(micros);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}")
}

/// `samcli.lib.deploy.utils.FailureMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FailureMode {
    #[default]
    Rollback,
    Delete,
    DoNothing,
}

impl FailureMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "ROLLBACK" => Some(FailureMode::Rollback),
            "DELETE" => Some(FailureMode::Delete),
            "DO_NOTHING" => Some(FailureMode::DoNothing),
            _ => None,
        }
    }
}

/// `--output text|json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputMode {
    #[default]
    Text,
    Json,
}

// ---------------------------------------------------------------------------------------
// Waiters.

/// The botocore waiters upstream uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waiter {
    ChangeSetCreateComplete,
    StackCreateComplete,
    StackUpdateComplete,
    StackDeleteComplete,
}

impl Waiter {
    fn name(self) -> &'static str {
        match self {
            Waiter::ChangeSetCreateComplete => "ChangeSetCreateComplete",
            Waiter::StackCreateComplete => "StackCreateComplete",
            Waiter::StackUpdateComplete => "StackUpdateComplete",
            Waiter::StackDeleteComplete => "StackDeleteComplete",
        }
    }
}

/// `botocore.exceptions.WaiterError`: its message and the last response's status fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaiterError {
    pub message: String,
    pub status: Option<String>,
    pub status_reason: Option<String>,
}

enum Poll {
    Success,
    Failure(String),
    Retry,
}

/// Run a waiter. `delay` seconds between attempts, at most `max_attempts`.
pub async fn wait(
    cfn: &dyn CloudFormationApi,
    waiter: Waiter,
    stack_name: &str,
    change_set: Option<&str>,
    delay: f64,
    max_attempts: u32,
) -> std::result::Result<(), WaiterError> {
    let mut attempts = 0;
    let mut last: (Option<String>, Option<String>) = (None, None);
    loop {
        attempts += 1;
        let poll = match waiter {
            Waiter::ChangeSetCreateComplete => {
                match cfn
                    .describe_change_set(change_set.unwrap_or(""), stack_name, None)
                    .await
                {
                    Ok(d) => {
                        last = (Some(d.status.clone()), d.status_reason.clone());
                        match d.status.as_str() {
                            "CREATE_COMPLETE" => Poll::Success,
                            "FAILED" => Poll::Failure(
                                "Waiter encountered a terminal failure state: For expression \"Status\" we matched expected path: \"FAILED\"".into(),
                            ),
                            _ => Poll::Retry,
                        }
                    }
                    Err(e) => error_poll(&e, false),
                }
            }
            _ => match cfn.describe_stacks(stack_name).await {
                Ok(stacks) => {
                    let statuses: Vec<String> =
                        stacks.iter().map(|s| s.stack_status.clone()).collect();
                    last = (
                        statuses.first().cloned(),
                        stacks.first().and_then(|s| s.stack_status_reason.clone()),
                    );
                    stack_poll(waiter, &statuses)
                }
                Err(e) => error_poll(&e, waiter == Waiter::StackDeleteComplete),
            },
        };
        match poll {
            Poll::Success => return Ok(()),
            Poll::Failure(reason) => {
                return Err(WaiterError {
                    message: format!("Waiter {} failed: {reason}", waiter.name()),
                    status: last.0,
                    status_reason: last.1,
                })
            }
            Poll::Retry => {}
        }
        if attempts >= max_attempts {
            return Err(WaiterError {
                message: format!("Waiter {} failed: Max attempts exceeded", waiter.name()),
                status: last.0,
                status_reason: last.1,
            });
        }
        tokio::time::sleep(Duration::from_secs_f64(delay)).await;
    }
}

fn error_poll(e: &AwsError, validation_is_success: bool) -> Poll {
    match e {
        AwsError::Service { code, .. } if code == "ValidationError" => {
            if validation_is_success {
                Poll::Success
            } else {
                Poll::Failure("Waiter encountered a terminal failure state: Matched expected service error code: ValidationError".into())
            }
        }
        AwsError::Service { code, message } => {
            Poll::Failure(format!("An error occurred ({code}): {message}"))
        }
        other => Poll::Failure(other.to_string()),
    }
}

fn stack_poll(waiter: Waiter, statuses: &[String]) -> Poll {
    let (all_success, any_failure): (&[&str], &[&str]) = match waiter {
        Waiter::StackCreateComplete => (
            &[
                "CREATE_COMPLETE",
                "UPDATE_COMPLETE",
                "UPDATE_IN_PROGRESS",
                "UPDATE_COMPLETE_CLEANUP_IN_PROGRESS",
                "UPDATE_FAILED",
                "UPDATE_ROLLBACK_IN_PROGRESS",
                "UPDATE_ROLLBACK_FAILED",
                "UPDATE_ROLLBACK_COMPLETE_CLEANUP_IN_PROGRESS",
                "UPDATE_ROLLBACK_COMPLETE",
            ],
            &[
                "CREATE_FAILED",
                "DELETE_COMPLETE",
                "DELETE_FAILED",
                "ROLLBACK_FAILED",
                "ROLLBACK_COMPLETE",
            ],
        ),
        Waiter::StackUpdateComplete => (
            &["UPDATE_COMPLETE"],
            &[
                "UPDATE_FAILED",
                "UPDATE_ROLLBACK_FAILED",
                "UPDATE_ROLLBACK_COMPLETE",
            ],
        ),
        Waiter::StackDeleteComplete => (
            &["DELETE_COMPLETE"],
            &[
                "DELETE_FAILED",
                "CREATE_FAILED",
                "ROLLBACK_FAILED",
                "UPDATE_ROLLBACK_IN_PROGRESS",
                "UPDATE_ROLLBACK_FAILED",
                "UPDATE_ROLLBACK_COMPLETE",
                "UPDATE_COMPLETE",
            ],
        ),
        Waiter::ChangeSetCreateComplete => (&[], &[]),
    };
    // Acceptors are tried in order: success (pathAll) first, then failures (pathAny).
    for s in all_success {
        if !statuses.is_empty() && statuses.iter().all(|x| x == s) {
            return Poll::Success;
        }
    }
    for f in any_failure {
        if statuses.iter().any(|x| x == f) {
            return Poll::Failure(format!(
                "Waiter encountered a terminal failure state: For expression \"Stacks[].StackStatus\" we matched expected path: \"{f}\" at least once"
            ));
        }
    }
    Poll::Retry
}

// ---------------------------------------------------------------------------------------
// Deployer.

const CHANGESET_NAMES: [&str; 4] = [
    "Operation",
    "LogicalResourceId",
    "ResourceType",
    "Replacement",
];
const EVENT_NAMES: [&str; 4] = [
    "ResourceStatus",
    "ResourceType",
    "LogicalResourceId",
    "ResourceStatusReason",
];

/// `Deployer`.
pub struct Deployer {
    pub cfn: Arc<dyn CloudFormationApi>,
    pub changeset_prefix: String,
    /// `SAM_CLI_POLL_DELAY` (seconds, default 5 for deploy, 0.5 for the class default).
    pub client_sleep: f64,
    pub output_mode: OutputMode,
    pub console: Console,
    pub clock: Arc<dyn Clock>,
    pub max_attempts: u32,
    pub backoff: f64,
}

/// What `create_and_wait_for_changeset` returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeSetResult {
    pub id: String,
    pub stack_id: String,
    pub changeset_type: String,
}

impl Deployer {
    pub fn new(cfn: Arc<dyn CloudFormationApi>, console: Console) -> Self {
        Deployer {
            cfn,
            changeset_prefix: "samcli-deploy".into(),
            client_sleep: 0.5,
            output_mode: OutputMode::Text,
            console,
            clock: Arc::new(SystemClock),
            max_attempts: 3,
            backoff: 2.0,
        }
    }

    fn deploy_failed(stack_name: &str, msg: String) -> DeployError {
        DeployError::DeployFailed {
            stack_name: stack_name.into(),
            msg,
        }
    }

    /// `_create_deploy_error`: a CloudFormation `Fn::FindInMap` key miss in a mapping SAM
    /// CLI generated for a dynamic `Fn::ForEach` artifact (`SAMCodeUri<Loop>`) becomes
    /// `MissingMappingKeyError` (re-package guidance); anything else `DeployFailedError`.
    fn create_deploy_error(stack_name: &str, msg: String) -> DeployError {
        if let Some((key, mapping)) = parse_findmap_error(&msg) {
            if cfn_language_extensions::utils::is_sam_generated_mapping(&mapping) {
                return Self::deploy_failed(
                    stack_name,
                    missing_mapping_key_message(stack_name, &key, &mapping, &msg),
                );
            }
        }
        Self::deploy_failed(stack_name, msg)
    }

    /// `has_stack`: exists and is not `REVIEW_IN_PROGRESS`.
    pub async fn has_stack(&self, stack_name: &str) -> Result<bool> {
        match self.cfn.describe_stacks(stack_name).await {
            Ok(stacks) => Ok(stacks
                .first()
                .is_some_and(|s| s.stack_status != "REVIEW_IN_PROGRESS")),
            Err(e) => {
                let msg = client_error("DescribeStacks", &e);
                if msg.contains(&format!("Stack with id {stack_name} does not exist")) {
                    Ok(false)
                } else {
                    Err(Self::deploy_failed(stack_name, msg))
                }
            }
        }
    }

    /// `_process_kwargs` for the template: upload it when an uploader is given.
    async fn template_source(
        &self,
        template: &str,
        s3: Option<&S3Uploader>,
    ) -> Result<(Option<String>, Option<String>)> {
        match s3 {
            Some(u) => {
                let remote = object_name(&archive::md5_hex(template.as_bytes()), Some("template"));
                let url = u
                    .upload_bytes(template.as_bytes().to_vec(), &remote)
                    .await?;
                let loc = parse_s3_url(&url, true).ok_or_else(|| {
                    DeployError::User(format!(
                        "URL given to the parse method is not a valid S3 url {url}"
                    ))
                })?;
                Ok((
                    None,
                    Some(u.to_path_style_s3_url(&loc.key, loc.version.as_deref())),
                ))
            }
            None => Ok((Some(template.to_string()), None)),
        }
    }

    /// `create_changeset`.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_changeset(
        &self,
        stack_name: &str,
        cfn_template: &str,
        parameter_values: &[Parameter],
        capabilities: Option<&[String]>,
        role_arn: Option<&str>,
        notification_arns: Option<&[String]>,
        s3_uploader: Option<&S3Uploader>,
        tags: &[Tag],
        deployment_config: Option<DeploymentConfig>,
    ) -> Result<(CreateChangeSetOutput, String)> {
        let (changeset_type, parameters) = if !self.has_stack(stack_name).await? {
            (
                "CREATE",
                parameter_values
                    .iter()
                    .filter(|p| !p.use_previous_value.unwrap_or(false))
                    .cloned()
                    .collect::<Vec<_>>(),
            )
        } else {
            let existing = self
                .cfn
                .get_template_summary(stack_name)
                .await
                .map_err(|e| {
                    Self::deploy_failed(stack_name, client_error("GetTemplateSummary", &e))
                })?;
            (
                "UPDATE",
                parameter_values
                    .iter()
                    .filter(|p| {
                        !(p.use_previous_value.unwrap_or(false)
                            && !existing.contains(&p.parameter_key))
                    })
                    .cloned()
                    .collect(),
            )
        };
        let now = self.clock.now_micros();
        let (template_body, template_url) = self.template_source(cfn_template, s3_uploader).await?;
        let input = CreateChangeSetInput {
            change_set_name: format!("{}{}", self.changeset_prefix, now.div_euclid(1_000_000)),
            stack_name: stack_name.into(),
            template_body,
            template_url,
            change_set_type: changeset_type.into(),
            parameters,
            description: Some(format!("Created by SAM CLI at {} UTC", isoformat_utc(now))),
            tags: tags.to_vec(),
            capabilities: capabilities.map(<[String]>::to_vec),
            role_arn: role_arn.map(str::to_string),
            notification_arns: notification_arns.map(<[String]>::to_vec),
            deployment_config,
        };
        match self.cfn.create_change_set(input).await {
            Ok(r) => Ok((r, changeset_type.into())),
            Err(e) => {
                let msg = client_error("CreateChangeSet", &e);
                if msg.contains("The bucket you are attempting to access must be addressed using the specified endpoint") {
                    Err(DeployError::DeployBucketInDifferentRegion(format!(
                        "Failed to create/update stack {stack_name}"
                    )))
                } else {
                    Err(DeployError::ChangeSet {
                        stack_name: stack_name.into(),
                        msg,
                    })
                }
            }
        }
    }

    /// `describe_changeset`: print the change table (or JSON lines) and return the
    /// changes grouped by action.
    pub async fn describe_changeset(
        &self,
        change_set_id: &str,
        stack_name: &str,
    ) -> Result<Vec<(String, Vec<[String; 3]>)>> {
        let mut groups: Vec<(String, Vec<[String; 3]>)> = ["Add", "Modify", "Remove"]
            .iter()
            .map(|a| (a.to_string(), Vec::new()))
            .collect();
        let mut any = false;
        let mut token: Option<String> = None;
        loop {
            let page = self
                .cfn
                .describe_change_set(change_set_id, stack_name, token.as_deref())
                .await
                .map_err(|e| {
                    Self::deploy_failed(stack_name, client_error("DescribeChangeSet", &e))
                })?;
            for c in page.changes {
                any = true;
                let row = [
                    c.logical_resource_id,
                    c.resource_type,
                    c.replacement.unwrap_or_else(|| "N/A".into()),
                ];
                match groups.iter_mut().find(|(a, _)| *a == c.action) {
                    Some((_, v)) => v.push(row),
                    None => groups.push((c.action, vec![row])),
                }
            }
            match page.next_token {
                Some(t) => token = Some(t),
                None => break,
            }
        }
        if self.output_mode == OutputMode::Json {
            for (action, rows) in &groups {
                for r in rows {
                    self.console.write(&format!(
                        "{}\n",
                        py_json(&json!({"type": "changeset", "action": action, "logical_id": r[0], "resource_type": r[1], "replacement": r[2]}))
                    ));
                }
            }
            return Ok(groups);
        }
        let layout = Layout::new(self.console.width(), 4);
        layout.header(
            &self.console,
            Some("CloudFormation stack changeset"),
            &CHANGESET_NAMES,
        );
        for (action, rows) in &groups {
            let shown = match action.as_str() {
                "Add" => "+ Add",
                "Modify" => "* Modify",
                "Remove" => "- Delete",
                other => other,
            };
            for r in rows {
                layout.columns(
                    &self.console,
                    &[shown, &r[0], &r[1], &r[2]],
                    WrapOptions::default(),
                );
            }
        }
        if !any {
            layout.columns(&self.console, &["-", "-", "-", "-"], WrapOptions::default());
        }
        layout.footer(&self.console);
        Ok(groups)
    }

    /// `wait_for_changeset`.
    pub async fn wait_for_changeset(&self, changeset_id: &str, stack_name: &str) -> Result<()> {
        if self.output_mode != OutputMode::Json {
            self.console
                .write("\n\nWaiting for changeset to be created..\n\n");
        }
        match wait(
            self.cfn.as_ref(),
            Waiter::ChangeSetCreateComplete,
            stack_name,
            Some(changeset_id),
            self.client_sleep,
            120,
        )
        .await
        {
            Ok(()) => Ok(()),
            Err(e) => {
                let (Some(status), Some(reason)) = (e.status.clone(), e.status_reason.clone())
                else {
                    return Err(DeployError::User(e.message));
                };
                if (status == "FAILED"
                    && reason.contains("The submitted information didn't contain changes."))
                    || reason.contains("No updates are to be performed")
                {
                    return Err(DeployError::ChangeEmpty {
                        stack_name: stack_name.into(),
                    });
                }
                Err(DeployError::ChangeSet {
                    stack_name: stack_name.into(),
                    msg: format!("ex: {} Status: {status}. Reason: {reason}", e.message),
                })
            }
        }
    }

    /// `execute_changeset`.
    pub async fn execute_changeset(
        &self,
        changeset_id: &str,
        stack_name: &str,
        disable_rollback: bool,
        express: bool,
    ) -> Result<()> {
        self.cfn
            .execute_change_set(ExecuteChangeSetInput {
                change_set_name: changeset_id.into(),
                stack_name: stack_name.into(),
                disable_rollback: if express {
                    None
                } else {
                    Some(disable_rollback)
                },
            })
            .await
            .map_err(|e| {
                Self::create_deploy_error(stack_name, client_error("ExecuteChangeSet", &e))
            })
    }

    /// `get_last_event_time(stack_name, default)` in µs.
    pub async fn get_last_event_time(&self, stack_name: &str, default_micros: i64) -> i64 {
        match self.cfn.describe_stack_events(stack_name, None).await {
            Ok(page) => page
                .stack_events
                .first()
                .map(|e| e.timestamp_micros)
                .unwrap_or(default_micros),
            Err(_) => default_micros,
        }
    }

    fn is_root_stack_event(e: &StackEvent) -> bool {
        e.resource_type == "AWS::CloudFormation::Stack"
            && e.stack_name == e.logical_resource_id
            && e.physical_resource_id == e.stack_id
    }

    /// `describe_stack_events`: stream new events until the root stack leaves
    /// `*_IN_PROGRESS`.
    pub async fn describe_stack_events(
        &self,
        stack_name: &str,
        mut marker: i64,
        on_failure: FailureMode,
    ) -> Result<()> {
        let layout = Layout::new(self.console.width(), 4);
        let text = self.output_mode == OutputMode::Text;
        if text {
            self.console.echo(&format!(
                "\nCloudFormation events from stack operations (refresh every {} seconds)",
                py_float(self.client_sleep)
            ));
            self.console.echo(&"-".repeat(layout.usable_width));
            self.console.echo(&layout.format_row(&EVENT_NAMES));
            self.console.echo(&"-".repeat(layout.usable_width));
        }
        let mut seen = std::collections::HashSet::new();
        let mut in_progress = true;
        let mut retry = 0u32;
        while in_progress && retry <= self.max_attempts {
            let delay = if retry > 0 { 0.0 } else { self.client_sleep };
            tokio::time::sleep(Duration::from_secs_f64(delay)).await;
            let mut new_events: std::collections::VecDeque<StackEvent> = Default::default();
            let mut token: Option<String> = None;
            let mut failed: Option<AwsError> = None;
            'pages: loop {
                let page = match self
                    .cfn
                    .describe_stack_events(stack_name, token.as_deref())
                    .await
                {
                    Ok(p) => p,
                    Err(e) => {
                        failed = Some(e);
                        break;
                    }
                };
                for ev in page.stack_events {
                    if ev.timestamp_micros <= marker {
                        break 'pages;
                    }
                    if seen.insert(ev.event_id.clone()) {
                        new_events.push_front(ev);
                    }
                }
                match page.next_token {
                    Some(t) => token = Some(t),
                    None => break,
                }
            }
            if let Some(e) = failed {
                let msg = client_error("DescribeStackEvents", &e);
                if msg.contains(&format!("Stack with id {stack_name} does not exist"))
                    && on_failure == FailureMode::Delete
                {
                    break;
                }
                retry += 1;
                if retry > self.max_attempts {
                    self.console.info(&format!(
                        "Describing stack events for {stack_name} failed: {msg}"
                    ));
                    break;
                }
                tokio::time::sleep(Duration::from_secs_f64(self.backoff.powi(retry as i32))).await;
                continue;
            }
            if let Some(last) = new_events.back() {
                marker = last.timestamp_micros;
            }
            for ev in &new_events {
                if text {
                    let status = match &ev.detailed_status {
                        Some(d) => format!("{} - {d}", ev.resource_status),
                        None => ev.resource_status.clone(),
                    };
                    let reason = ev
                        .resource_status_reason
                        .clone()
                        .unwrap_or_else(|| "-".into());
                    layout.columns(
                        &self.console,
                        &[&status, &ev.resource_type, &ev.logical_resource_id, &reason],
                        WrapOptions::default(),
                    );
                } else {
                    self.console.write(&format!(
                        "{}\n",
                        py_json(&json!({
                            "type": "event",
                            "status": ev.resource_status,
                            "detailed_status": ev.detailed_status,
                            "resource_type": ev.resource_type,
                            "logical_id": ev.logical_resource_id,
                            "reason": ev.resource_status_reason.clone().unwrap_or_default(),
                            "timestamp": isoformat_utc(ev.timestamp_micros),
                        }))
                    ));
                }
                if Self::is_root_stack_event(ev) && !ev.resource_status.contains("IN_PROGRESS") {
                    in_progress = false;
                    break;
                }
            }
            retry = 0;
        }
        if text {
            layout.footer(&self.console);
        }
        Ok(())
    }

    /// `wait_for_execute`.
    pub async fn wait_for_execute(
        &self,
        stack_name: &str,
        stack_operation: &str,
        disable_rollback: bool,
        on_failure: FailureMode,
        marker: i64,
        max_wait_duration: u32,
    ) -> Result<()> {
        if self.output_mode != OutputMode::Json {
            let now = self.clock.now_micros() + self.clock.local_offset_secs() * 1_000_000;
            self.console.write(&format!(
                "\n{} - Waiting for stack create/update to complete\n",
                strftime(now)
            ));
        }
        self.describe_stack_events(stack_name, marker, on_failure)
            .await?;
        let waiter = match stack_operation {
            "CREATE" => Waiter::StackCreateComplete,
            "UPDATE" => Waiter::StackUpdateComplete,
            other => {
                return Err(DeployError::User(format!(
                    "Invalid stack operation type {other}"
                )))
            }
        };
        let max_attempts = max_wait_duration * 60 / 30;
        if let Err(e) = wait(
            self.cfn.as_ref(),
            waiter,
            stack_name,
            None,
            30.0,
            max_attempts,
        )
        .await
        {
            if disable_rollback && on_failure != FailureMode::Delete {
                self.console.info(&format!(
                    "\nFailed to deploy. Automatic rollback disabled for this deployment.\n\nActions you can take next\n=========================\n[*] Fix issues and try deploying again\n[*] Roll back stack to the last known stable state: aws cloudformation rollback-stack --stack-name {stack_name}\n"
                ));
            }
            return Err(Self::create_deploy_error(stack_name, e.message));
        }
        match self.get_stack_outputs(stack_name, false).await {
            Ok(Some(outputs)) if !outputs.is_empty() => {
                if self.output_mode == OutputMode::Json {
                    let list: Vec<_> = outputs
                        .iter()
                        .map(|o| json!({"key": o.output_key, "value": o.output_value, "description": o.description.clone().unwrap_or_default()}))
                        .collect();
                    self.console.write(&format!(
                        "{}\n",
                        py_json(&json!({"type": "outputs", "stack_outputs": list}))
                    ));
                } else {
                    self.display_stack_outputs(&outputs);
                }
                Ok(())
            }
            Ok(_) => Ok(()),
            Err(e) if on_failure == FailureMode::Delete => {
                let _ = e;
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// `create_and_wait_for_changeset`.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_and_wait_for_changeset(
        &self,
        stack_name: &str,
        cfn_template: &str,
        parameter_values: &[Parameter],
        capabilities: Option<&[String]>,
        role_arn: Option<&str>,
        notification_arns: Option<&[String]>,
        s3_uploader: Option<&S3Uploader>,
        tags: &[Tag],
        deployment_config: Option<DeploymentConfig>,
    ) -> Result<ChangeSetResult> {
        let (r, t) = self
            .create_changeset(
                stack_name,
                cfn_template,
                parameter_values,
                capabilities,
                role_arn,
                notification_arns,
                s3_uploader,
                tags,
                deployment_config,
            )
            .await?;
        self.wait_for_changeset(&r.id, stack_name).await?;
        self.describe_changeset(&r.id, stack_name).await?;
        Ok(ChangeSetResult {
            id: r.id,
            stack_id: r.stack_id,
            changeset_type: t,
        })
    }

    /// `_display_stack_outputs`.
    pub fn display_stack_outputs(&self, outputs: &[StackOutput]) {
        let layout = Layout::new(self.console.width(), 1);
        layout.header(
            &self.console,
            Some("CloudFormation outputs from deployed stack"),
            &["Outputs"],
        );
        let opts = WrapOptions {
            replace_whitespace: false,
            break_long_words: false,
            drop_whitespace: false,
        };
        for (i, o) in outputs.iter().enumerate() {
            for (k, v) in [
                ("Key", Some(o.output_key.clone())),
                (
                    "Description",
                    Some(o.description.clone().unwrap_or_else(|| "-".into())),
                ),
                ("Value", o.output_value.clone()),
            ] {
                let v = v.unwrap_or_else(|| "None".into());
                let line = format!("{}{}", pad(k, MIN_OFFSET), pad(&v, MIN_OFFSET));
                layout.columns(&self.console, &[&line], opts);
            }
            if i + 1 < outputs.len() {
                self.console.echo("");
            }
        }
        layout.footer(&self.console);
    }

    /// `get_stack_outputs(stack_name, echo)`.
    pub async fn get_stack_outputs(
        &self,
        stack_name: &str,
        echo: bool,
    ) -> Result<Option<Vec<StackOutput>>> {
        let stacks = self.cfn.describe_stacks(stack_name).await.map_err(|e| {
            DeployError::DeployStackOutputFailed {
                stack_name: stack_name.into(),
                msg: client_error("DescribeStacks", &e),
            }
        })?;
        let outputs = stacks.first().and_then(|s| s.outputs.clone());
        if echo {
            if let Some(o) = &outputs {
                self.console
                    .write(&format!("\nStack {stack_name} outputs:\n"));
                self.display_stack_outputs(o);
            }
        }
        Ok(outputs)
    }

    /// `rollback_delete_stack` (`--on-failure DELETE`).
    pub async fn rollback_delete_stack(&self, stack_name: &str) -> Result<()> {
        let status = |stacks: Vec<sam_common::aws::cloudformation::Stack>| {
            stacks.first().map(|s| s.stack_status.clone())
        };
        let mut current = match self.cfn.describe_stacks(stack_name).await {
            Ok(s) => status(s),
            Err(_) => return Err(DeployError::DeployStackStatusMissing(stack_name.into())),
        };
        let Some(state) = current.clone() else {
            self.console
                .info(&format!("Stack {stack_name} is not found, skipping"));
            return Ok(());
        };
        if state == "UPDATE_FAILED" {
            self.console.info(&format!(
                "Stack {stack_name} failed to update, rolling back stack to previous state..."
            ));
            let marker = self.get_last_event_time(stack_name, 0).await;
            self.cfn
                .rollback_stack(stack_name)
                .await
                .map_err(|_| DeployError::DeployStackStatusMissing(stack_name.into()))?;
            self.describe_stack_events(stack_name, marker, FailureMode::Delete)
                .await?;
            for _ in 0..120 {
                let s = self
                    .cfn
                    .describe_stacks(stack_name)
                    .await
                    .ok()
                    .and_then(status)
                    .unwrap_or_default();
                if s.contains("ROLLBACK_COMPLETE") || s == "ROLLBACK_FAILED" {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            current = self
                .cfn
                .describe_stacks(stack_name)
                .await
                .ok()
                .and_then(status);
        }
        let current = current.unwrap_or_default();
        if ["CREATE_FAILED", "ROLLBACK_COMPLETE", "ROLLBACK_FAILED"].contains(&current.as_str()) {
            self.console.info(&format!(
                "Stack {stack_name} failed to create/update correctly, deleting stack"
            ));
            let marker = self.get_last_event_time(stack_name, 0).await;
            self.cfn
                .delete_stack(sam_common::aws::cloudformation::DeleteStackInput {
                    stack_name: stack_name.into(),
                    ..Default::default()
                })
                .await
                .map_err(|_| DeployError::DeployStackStatusMissing(stack_name.into()))?;
            if current == "CREATE_FAILED" {
                self.describe_stack_events(stack_name, marker, FailureMode::Delete)
                    .await?;
            }
            match wait(self.cfn.as_ref(), Waiter::StackDeleteComplete, stack_name, None, 30.0, 120).await {
                Ok(()) => self.console.info(&format!("\nStack {stack_name} has been deleted")),
                Err(_) => self.console.info(&format!(
                    "\nStack {stack_name} failed to delete properly! Please manually clean up any persistent resources."
                )),
            }
        } else {
            self.console
                .info(&format!("Stack {stack_name} has rolled back successfully"));
        }
        Ok(())
    }
}

/// Python `str(float)` for the poll delay (`5.0`, `0.5`).
fn py_float(f: f64) -> String {
    sam_template::pyjson::float_repr(f)
}

/// `error_code` re-export for callers matching service errors.
pub fn code_of(e: &AwsError) -> Option<&str> {
    error_code(e)
}

static FINDMAP_KEY_NOT_FOUND: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r#"Fn::FindInMap.*Key\s+(?:'([^']+)'|"([^"]+)"|(\S+))\s+not found in Mapping\s+(?:'([^']+)'|"([^"]+)"|(\S+))"#,
    )
    .expect("regex")
});

/// `parse_findmap_error`: `(missing_key, mapping_name)` of a CloudFormation
/// "Fn::FindInMap - Key 'X' not found in Mapping 'Y'" message.
pub fn parse_findmap_error(message: &str) -> Option<(String, String)> {
    let c = FINDMAP_KEY_NOT_FOUND.captures(message)?;
    let pick = |a: usize| {
        (a..a + 3)
            .find_map(|i| c.get(i))
            .map(|m| m.as_str().to_string())
    };
    Some((pick(1)?, pick(4)?))
}

/// `MissingMappingKeyError`'s message (passed as `DeployFailedError`'s `msg`, as upstream).
fn missing_mapping_key_message(
    stack_name: &str,
    key: &str,
    mapping: &str,
    original: &str,
) -> String {
    format!(
        "Failed to create/update the stack: {stack_name}\n\nError: Fn::FindInMap - Key '{key}' not found in Mapping '{mapping}'\n\nThis error typically occurs when:\n  - The template was packaged with certain parameter values\n  - You are deploying with different parameter values that include '{key}'\n  - The Mappings generated during packaging don't include an entry for '{key}'\n\nTo fix this issue:\n  1. Re-run 'sam package' with the same parameter values you want to use for deployment\n  2. Then run 'sam deploy' with those same parameter values\n\nExample:\n  sam package --parameter-overrides YourParamName=\"value1,value2,{key}\" ...\n  sam deploy --parameter-overrides YourParamName=\"value1,value2,{key}\" ...\n\nNote: When using Fn::ForEach with dynamic artifact properties (like CodeUri: ./services/${{Name}}),\nthe collection values are fixed at package time. Any new values added at deploy time\nwill not have corresponding artifacts in S3.\n\nOriginal CloudFormation error: {original}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Texts from Python sam 1.174.1 `Deployer._create_deploy_error("st", m)`.
    #[test]
    fn findinmap_errors_on_generated_mappings_get_repackage_guidance() {
        let m = "Template error: Fn::FindInMap - Key 'Products' not found in Mapping 'SAMCodeUriServices'";
        let want = "Failed to create/update the stack: st, Failed to create/update the stack: st\n\nError: Fn::FindInMap - Key 'Products' not found in Mapping 'SAMCodeUriServices'\n\nThis error typically occurs when:\n  - The template was packaged with certain parameter values\n  - You are deploying with different parameter values that include 'Products'\n  - The Mappings generated during packaging don't include an entry for 'Products'\n\nTo fix this issue:\n  1. Re-run 'sam package' with the same parameter values you want to use for deployment\n  2. Then run 'sam deploy' with those same parameter values\n\nExample:\n  sam package --parameter-overrides YourParamName=\"value1,value2,Products\" ...\n  sam deploy --parameter-overrides YourParamName=\"value1,value2,Products\" ...\n\nNote: When using Fn::ForEach with dynamic artifact properties (like CodeUri: ./services/${Name}),\nthe collection values are fixed at package time. Any new values added at deploy time\nwill not have corresponding artifacts in S3.\n\nOriginal CloudFormation error: Template error: Fn::FindInMap - Key 'Products' not found in Mapping 'SAMCodeUriServices'";
        assert_eq!(
            Deployer::create_deploy_error("st", m.into()).to_string(),
            want
        );
        let m = "Fn::FindInMap - Key \"x\" not found in Mapping RegionMap";
        assert_eq!(
            Deployer::create_deploy_error("st", m.into()).to_string(),
            format!("Failed to create/update the stack: st, {m}")
        );
        assert_eq!(
            parse_findmap_error(m),
            Some(("x".to_string(), "RegionMap".to_string()))
        );
        assert_eq!(
            Deployer::create_deploy_error("st", "other".into()).to_string(),
            "Failed to create/update the stack: st, other"
        );
    }

    #[test]
    fn time_formatting() {
        // 2023-11-14T22:13:20Z
        let t = 1_700_000_000_000_000;
        assert_eq!(isoformat_utc(t), "2023-11-14T22:13:20+00:00");
        assert_eq!(isoformat_utc(t + 1234), "2023-11-14T22:13:20.001234+00:00");
        assert_eq!(strftime(t), "2023-11-14 22:13:20");
        assert_eq!(civil(0), (1970, 1, 1, 0, 0, 0, 0));
        assert_eq!(py_float(5.0), "5.0");
    }

    #[test]
    fn stack_waiter_acceptors() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(matches!(
            stack_poll(Waiter::StackCreateComplete, &s(&["CREATE_COMPLETE"])),
            Poll::Success
        ));
        assert!(matches!(
            stack_poll(Waiter::StackCreateComplete, &s(&["CREATE_IN_PROGRESS"])),
            Poll::Retry
        ));
        match stack_poll(Waiter::StackCreateComplete, &s(&["ROLLBACK_COMPLETE"])) {
            Poll::Failure(r) => assert!(r.ends_with("\"ROLLBACK_COMPLETE\" at least once")),
            _ => panic!(),
        }
        assert!(matches!(
            stack_poll(Waiter::StackDeleteComplete, &s(&["UPDATE_COMPLETE"])),
            Poll::Failure(_)
        ));
    }
}
