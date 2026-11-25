//! The CloudFormation calls `sam deploy`, `sam delete` and the managed-bucket bootstrap
//! make (upstream `samcli/lib/deploy/deployer.py`, `samcli/lib/delete/cfn_utils.py`,
//! `samcli/lib/utils/managed_cloudformation_stack.py`), as a trait plus two test doubles:
//!
//! * [`InMemoryCloudFormation`]: a small simulator (stacks, change sets, events) that
//!   answers like the service for the happy and the common failure paths.
//! * [`ReplayCloudFormation`]: replays a recorded request/response script and fails on
//!   the first request that does not match the recording.
//!
//! Field names serialize in the service's PascalCase so recordings read like the
//! CloudFormation API reference. Waiters are not here: `sam-deploy` polls with these calls.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;

use super::s3::{BoxFuture, InMemoryS3};
use super::AwsError;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Tag {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Parameter {
    pub parameter_key: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub parameter_value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub use_previous_value: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct StackOutput {
    pub output_key: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub output_value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Stack {
    pub stack_name: String,
    #[serde(default)]
    pub stack_id: String,
    pub stack_status: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub stack_status_reason: Option<String>,
    /// `None` when the response has no `Outputs` key (upstream distinguishes it).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub outputs: Option<Vec<StackOutput>>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub tags: Option<Vec<Tag>>,
    #[serde(default)]
    pub enable_termination_protection: bool,
}

/// `DeploymentConfig` (CloudFormation Express mode, `--express`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct DeploymentConfig {
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub disable_rollback: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct CreateChangeSetInput {
    pub change_set_name: String,
    pub stack_name: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub template_body: Option<String>,
    #[serde(
        rename = "TemplateURL",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub template_url: Option<String>,
    pub change_set_type: String,
    #[serde(default)]
    pub parameters: Vec<Parameter>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub description: Option<String>,
    #[serde(default)]
    pub tags: Vec<Tag>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub capabilities: Option<Vec<String>>,
    #[serde(rename = "RoleARN", skip_serializing_if = "Option::is_none", default)]
    pub role_arn: Option<String>,
    #[serde(
        rename = "NotificationARNs",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub notification_arns: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub deployment_config: Option<DeploymentConfig>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct CreateChangeSetOutput {
    pub id: String,
    pub stack_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ResourceChange {
    pub action: String,
    pub logical_resource_id: String,
    pub resource_type: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub replacement: Option<String>,
}

/// One page of `DescribeChangeSet`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ChangeSetDescription {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub status_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub execution_status: Option<String>,
    /// Each entry is `{"ResourceChange": {...}}` in the API; flattened here.
    #[serde(default)]
    pub changes: Vec<ResourceChange>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub next_token: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ExecuteChangeSetInput {
    pub change_set_name: String,
    pub stack_name: String,
    /// Left out in Express mode (upstream does not send it then).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub disable_rollback: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct StackEvent {
    pub event_id: String,
    pub stack_id: String,
    pub stack_name: String,
    pub logical_resource_id: String,
    #[serde(default)]
    pub physical_resource_id: String,
    pub resource_type: String,
    /// Microseconds since the Unix epoch (UTC).
    pub timestamp_micros: i64,
    pub resource_status: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub resource_status_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub detailed_status: Option<String>,
}

/// One page of `DescribeStackEvents` (newest first, as the service returns them).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct StackEventsPage {
    pub stack_events: Vec<StackEvent>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub next_token: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct DeleteStackInput {
    pub stack_name: String,
    #[serde(default)]
    pub retain_resources: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub deployment_config: Option<DeploymentConfig>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ChangeSetSummary {
    pub change_set_name: String,
}

/// The CloudFormation operations upstream calls.
pub trait CloudFormationApi: Send + Sync {
    /// `DescribeStacks`; a missing stack is a `ValidationError` whose message contains
    /// `Stack with id <name> does not exist`.
    fn describe_stacks<'a>(
        &'a self,
        stack_name: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Stack>, AwsError>>;
    /// `GetTemplateSummary`: the template's parameter keys.
    fn get_template_summary<'a>(
        &'a self,
        stack_name: &'a str,
    ) -> BoxFuture<'a, Result<Vec<String>, AwsError>>;
    fn create_change_set(
        &self,
        input: CreateChangeSetInput,
    ) -> BoxFuture<'_, Result<CreateChangeSetOutput, AwsError>>;
    fn describe_change_set<'a>(
        &'a self,
        change_set_name: &'a str,
        stack_name: &'a str,
        next_token: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ChangeSetDescription, AwsError>>;
    fn execute_change_set(
        &self,
        input: ExecuteChangeSetInput,
    ) -> BoxFuture<'_, Result<(), AwsError>>;
    fn describe_stack_events<'a>(
        &'a self,
        stack_name: &'a str,
        next_token: Option<&'a str>,
    ) -> BoxFuture<'a, Result<StackEventsPage, AwsError>>;
    fn delete_stack(&self, input: DeleteStackInput) -> BoxFuture<'_, Result<(), AwsError>>;
    fn rollback_stack<'a>(&'a self, stack_name: &'a str) -> BoxFuture<'a, Result<(), AwsError>>;
    /// `GetTemplate` (`TemplateStage`, optional `ChangeSetName`): the `TemplateBody` text.
    fn get_template<'a>(
        &'a self,
        stack_name: &'a str,
        stage: &'a str,
        change_set_name: Option<&'a str>,
    ) -> BoxFuture<'a, Result<String, AwsError>>;
    fn list_change_sets<'a>(
        &'a self,
        stack_name: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ChangeSetSummary>, AwsError>>;
}

/// The service's answer for a stack that is not there.
pub fn stack_does_not_exist(stack_name: &str) -> AwsError {
    AwsError::Service {
        code: "ValidationError".into(),
        message: format!("Stack with id {stack_name} does not exist"),
    }
}

// ---------------------------------------------------------------------------------------
// Simulator.

#[derive(Debug, Clone)]
struct SimChangeSet {
    id: String,
    name: String,
    change_set_type: String,
    template: String,
    status: String,
    status_reason: Option<String>,
    changes: Vec<ResourceChange>,
}

#[derive(Debug, Clone)]
struct SimStack {
    stack: Stack,
    template: Option<String>,
    parameters: Vec<String>,
    change_sets: Vec<SimChangeSet>,
    events: Vec<StackEvent>,
}

/// A CloudFormation simulator for tests.
///
/// * `CreateChangeSet` computes `Add`/`Modify`/`Remove` from the `Resources` keys of the
///   old and new template (JSON or YAML-as-text compare: a resource whose JSON text is
///   unchanged is not listed); an empty change set is `FAILED` with upstream's reason.
/// * `ExecuteChangeSet` moves the stack to `CREATE_COMPLETE`/`UPDATE_COMPLETE` (or to the
///   failure status set with [`Self::fail_next_execute`]) and appends events.
/// * Every call is logged as `(operation, request JSON)`.
/// * A `TemplateURL` is read from the [`InMemoryS3`] given with [`Self::with_s3`]
///   (path-style URL), or from [`Self::register_template_url`].
#[derive(Debug, Default)]
pub struct InMemoryCloudFormation {
    state: Mutex<SimState>,
    s3: Option<Arc<InMemoryS3>>,
}

/// `https://<host>/<bucket>/<key>[?versionId=..]` -> `(bucket, key)`.
fn path_style(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("https://")?;
    let rest = rest.split('?').next()?;
    let (_, path) = rest.split_once('/')?;
    path.split_once('/')
}

#[derive(Debug, Default)]
struct SimState {
    stacks: BTreeMap<String, SimStack>,
    calls: Vec<(String, Value)>,
    clock_micros: i64,
    seq: u64,
    fail_next_execute: Option<(String, String)>,
    /// Templates by `TemplateURL`, for change sets created from S3.
    url_templates: BTreeMap<String, String>,
}

/// `parse` hook: the simulator needs the `Resources` of a template, but sam-common has
/// no YAML loader; a template that is not JSON is diffed as one opaque resource set.
fn resources_of(template: &str) -> BTreeMap<String, String> {
    match serde_json::from_str::<Value>(template) {
        Ok(Value::Object(m)) => m
            .get("Resources")
            .and_then(Value::as_object)
            .map(|r| {
                r.iter()
                    .map(|(k, v)| {
                        let ty = v
                            .get("Type")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        (k.clone(), format!("{ty}\u{0}{v}"))
                    })
                    .collect()
            })
            .unwrap_or_default(),
        _ => yaml_resource_names(template),
    }
}

/// Logical IDs and types of a block-YAML template's `Resources` (two-space indent, as
/// `yaml_dump` writes): enough for the simulator to list changes.
fn yaml_resource_names(template: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut in_resources = false;
    let mut current: Option<(String, String)> = None;
    for line in template.lines() {
        if !line.starts_with(' ') && !line.is_empty() {
            if let Some((k, body)) = current.take() {
                out.insert(k, body);
            }
            in_resources = line.trim_end() == "Resources:";
            continue;
        }
        if !in_resources {
            continue;
        }
        if line.starts_with("  ") && !line.starts_with("   ") && line.trim_end().ends_with(':') {
            if let Some((k, body)) = current.take() {
                out.insert(k, body);
            }
            current = Some((line.trim().trim_end_matches(':').to_string(), String::new()));
        } else if let Some((_, body)) = current.as_mut() {
            body.push_str(line);
            body.push('\n');
        }
    }
    if let Some((k, body)) = current.take() {
        out.insert(k, body);
    }
    out.into_iter()
        .map(|(k, body)| {
            let ty = body
                .lines()
                .find_map(|l| l.trim().strip_prefix("Type: "))
                .unwrap_or("")
                .to_string();
            (k, format!("{ty}\u{0}{body}"))
        })
        .collect()
}

/// Outputs of a JSON template once "deployed": `{"Ref": X}` becomes
/// `<stack>-<x>` (lowercase, like a generated physical ID), strings stay, anything else
/// is its JSON text.
fn template_outputs(stack_name: &str, template: &str) -> Vec<StackOutput> {
    let Ok(Value::Object(m)) = serde_json::from_str::<Value>(template) else {
        return Vec::new();
    };
    let Some(outputs) = m.get("Outputs").and_then(Value::as_object) else {
        return Vec::new();
    };
    outputs
        .iter()
        .map(|(k, o)| {
            let v = o.get("Value").cloned().unwrap_or(Value::Null);
            let value = match &v {
                Value::String(s) => s.clone(),
                Value::Object(r) if r.get("Ref").is_some_and(Value::is_string) => {
                    format!("{stack_name}-{}", r["Ref"].as_str().unwrap_or("")).to_lowercase()
                }
                other => other.to_string(),
            };
            StackOutput {
                output_key: k.clone(),
                output_value: Some(value),
                description: o
                    .get("Description")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            }
        })
        .collect()
}

fn template_parameters(template: &str) -> Vec<String> {
    match serde_json::from_str::<Value>(template) {
        Ok(Value::Object(m)) => m
            .get("Parameters")
            .and_then(Value::as_object)
            .map(|p| p.keys().cloned().collect())
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

impl InMemoryCloudFormation {
    pub fn new() -> Self {
        Self::default()
    }

    /// Seed an existing stack (status, template text, outputs, tags).
    pub fn with_stack(self, stack: Stack, template: Option<&str>) -> Self {
        {
            let mut st = self.lock();
            let params = template.map(template_parameters).unwrap_or_default();
            st.stacks.insert(
                stack.stack_name.clone(),
                SimStack {
                    stack,
                    template: template.map(str::to_string),
                    parameters: params,
                    change_sets: Vec::new(),
                    events: Vec::new(),
                },
            );
        }
        self
    }

    /// Read `TemplateURL`s from this S3.
    pub fn with_s3(mut self, s3: Arc<InMemoryS3>) -> Self {
        self.s3 = Some(s3);
        self
    }

    /// Resolve `TemplateURL` change sets to this text.
    pub fn register_template_url(&self, url: &str, template: &str) {
        self.lock()
            .url_templates
            .insert(url.to_string(), template.to_string());
    }

    /// Make the next `ExecuteChangeSet` end the stack in `status` with `reason`.
    pub fn fail_next_execute(&self, status: &str, reason: &str) {
        self.lock().fail_next_execute = Some((status.to_string(), reason.to_string()));
    }

    /// Set stack outputs reported after the next successful execute.
    pub fn set_outputs(&self, stack_name: &str, outputs: Vec<StackOutput>) {
        if let Some(s) = self.lock().stacks.get_mut(stack_name) {
            s.stack.outputs = Some(outputs);
        }
    }

    pub fn calls(&self) -> Vec<(String, Value)> {
        self.lock().calls.clone()
    }

    pub fn operations(&self) -> Vec<String> {
        self.lock().calls.iter().map(|(op, _)| op.clone()).collect()
    }

    pub fn stack(&self, stack_name: &str) -> Option<Stack> {
        self.lock().stacks.get(stack_name).map(|s| s.stack.clone())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SimState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl SimState {
    fn log(&mut self, op: &str, req: Value) {
        self.calls.push((op.to_string(), req));
    }

    fn tick(&mut self) -> i64 {
        self.clock_micros += 1_000_000;
        1_700_000_000_000_000 + self.clock_micros
    }

    fn event(
        &mut self,
        stack_name: &str,
        logical: &str,
        rtype: &str,
        status: &str,
        reason: Option<&str>,
    ) {
        let ts = self.tick();
        self.seq += 1;
        let seq = self.seq;
        let Some(s) = self.stacks.get_mut(stack_name) else {
            return;
        };
        let stack_id = s.stack.stack_id.clone();
        let physical = if rtype == "AWS::CloudFormation::Stack" && logical == stack_name {
            stack_id.clone()
        } else {
            format!("{logical}-physical")
        };
        s.events.push(StackEvent {
            event_id: format!("event-{seq}"),
            stack_id,
            stack_name: stack_name.to_string(),
            logical_resource_id: logical.to_string(),
            physical_resource_id: physical,
            resource_type: rtype.to_string(),
            timestamp_micros: ts,
            resource_status: status.to_string(),
            resource_status_reason: reason.map(str::to_string),
            detailed_status: None,
        });
    }
}

fn to_value<T: Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

impl CloudFormationApi for InMemoryCloudFormation {
    fn describe_stacks<'a>(
        &'a self,
        stack_name: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Stack>, AwsError>> {
        Box::pin(async move {
            let mut st = self.lock();
            st.log(
                "DescribeStacks",
                serde_json::json!({ "StackName": stack_name }),
            );
            // StackName accepts the name or the stack ID.
            st.stacks
                .get(stack_name)
                .or_else(|| st.stacks.values().find(|s| s.stack.stack_id == stack_name))
                .map(|s| vec![s.stack.clone()])
                .ok_or_else(|| stack_does_not_exist(stack_name))
        })
    }

    fn get_template_summary<'a>(
        &'a self,
        stack_name: &'a str,
    ) -> BoxFuture<'a, Result<Vec<String>, AwsError>> {
        Box::pin(async move {
            let mut st = self.lock();
            st.log(
                "GetTemplateSummary",
                serde_json::json!({ "StackName": stack_name }),
            );
            st.stacks
                .get(stack_name)
                .map(|s| s.parameters.clone())
                .ok_or_else(|| stack_does_not_exist(stack_name))
        })
    }

    fn create_change_set(
        &self,
        input: CreateChangeSetInput,
    ) -> BoxFuture<'_, Result<CreateChangeSetOutput, AwsError>> {
        Box::pin(async move {
            let mut st = self.lock();
            st.log("CreateChangeSet", to_value(&input));
            let template = match (&input.template_body, &input.template_url) {
                (Some(b), _) => b.clone(),
                (None, Some(url)) => match st.url_templates.get(url) {
                    Some(t) => t.clone(),
                    None => path_style(url)
                        .and_then(|(b, k)| self.s3.as_ref()?.object(b, k))
                        .map(|o| String::from_utf8_lossy(&o.body).into_owned())
                        .unwrap_or_default(),
                },
                _ => {
                    return Err(AwsError::Service {
                        code: "ValidationError".into(),
                        message: "Either Template URL or Template Body must be specified.".into(),
                    })
                }
            };
            let exists = st.stacks.contains_key(&input.stack_name);
            if input.change_set_type == "CREATE" && exists {
                let status = &st.stacks[&input.stack_name].stack.stack_status;
                if status != "REVIEW_IN_PROGRESS" {
                    return Err(AwsError::Service {
                        code: "AlreadyExistsException".into(),
                        message: format!("Stack [{}] already exists", input.stack_name),
                    });
                }
            }
            if input.change_set_type == "UPDATE" && !exists {
                return Err(stack_does_not_exist(&input.stack_name));
            }
            st.seq += 1;
            let seq = st.seq;
            let stack_id = format!(
                "arn:aws:cloudformation:us-east-1:123456789012:stack/{}/{:08}",
                input.stack_name, seq
            );
            let id = format!(
                "arn:aws:cloudformation:us-east-1:123456789012:changeSet/{}/{:08}",
                input.change_set_name, seq
            );
            if !exists {
                st.stacks.insert(
                    input.stack_name.clone(),
                    SimStack {
                        stack: Stack {
                            stack_name: input.stack_name.clone(),
                            stack_id: stack_id.clone(),
                            stack_status: "REVIEW_IN_PROGRESS".into(),
                            tags: Some(input.tags.clone()),
                            ..Stack::default()
                        },
                        template: None,
                        parameters: Vec::new(),
                        change_sets: Vec::new(),
                        events: Vec::new(),
                    },
                );
                st.event(
                    &input.stack_name,
                    &input.stack_name,
                    "AWS::CloudFormation::Stack",
                    "REVIEW_IN_PROGRESS",
                    Some("User Initiated"),
                );
            }
            let s = st
                .stacks
                .get_mut(&input.stack_name)
                .expect("inserted above");
            let old = s.template.as_deref().map(resources_of).unwrap_or_default();
            let new = resources_of(&template);
            let mut changes = Vec::new();
            for (k, v) in &new {
                let rtype = v.split('\u{0}').next().unwrap_or("").to_string();
                match old.get(k) {
                    None => changes.push(ResourceChange {
                        action: "Add".into(),
                        logical_resource_id: k.clone(),
                        resource_type: rtype,
                        replacement: None,
                    }),
                    Some(o) if o != v => changes.push(ResourceChange {
                        action: "Modify".into(),
                        logical_resource_id: k.clone(),
                        resource_type: rtype,
                        replacement: Some("False".into()),
                    }),
                    _ => {}
                }
            }
            for (k, v) in &old {
                if !new.contains_key(k) {
                    changes.push(ResourceChange {
                        action: "Remove".into(),
                        logical_resource_id: k.clone(),
                        resource_type: v.split('\u{0}').next().unwrap_or("").to_string(),
                        replacement: None,
                    });
                }
            }
            let (status, reason) = if changes.is_empty() {
                (
                    "FAILED".to_string(),
                    Some("The submitted information didn't contain changes. Submit different information to create a change set.".to_string()),
                )
            } else {
                ("CREATE_COMPLETE".to_string(), None)
            };
            let real_stack_id = s.stack.stack_id.clone();
            s.change_sets.push(SimChangeSet {
                id: id.clone(),
                name: input.change_set_name.clone(),
                change_set_type: input.change_set_type.clone(),
                template,
                status,
                status_reason: reason,
                changes,
            });
            Ok(CreateChangeSetOutput {
                id,
                stack_id: real_stack_id,
            })
        })
    }

    fn describe_change_set<'a>(
        &'a self,
        change_set_name: &'a str,
        stack_name: &'a str,
        next_token: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ChangeSetDescription, AwsError>> {
        Box::pin(async move {
            let mut st = self.lock();
            st.log(
                "DescribeChangeSet",
                serde_json::json!({ "ChangeSetName": change_set_name, "StackName": stack_name, "NextToken": next_token }),
            );
            let cs = st
                .stacks
                .get(stack_name)
                .and_then(|s| {
                    s.change_sets
                        .iter()
                        .find(|c| c.id == change_set_name || c.name == change_set_name)
                })
                .cloned()
                .ok_or_else(|| AwsError::Service {
                    code: "ChangeSetNotFound".into(),
                    message: format!("ChangeSet [{change_set_name}] does not exist"),
                })?;
            Ok(ChangeSetDescription {
                status: cs.status,
                status_reason: cs.status_reason,
                execution_status: Some("AVAILABLE".into()),
                changes: cs.changes,
                next_token: None,
            })
        })
    }

    fn execute_change_set(
        &self,
        input: ExecuteChangeSetInput,
    ) -> BoxFuture<'_, Result<(), AwsError>> {
        Box::pin(async move {
            let mut st = self.lock();
            st.log("ExecuteChangeSet", to_value(&input));
            let fail = st.fail_next_execute.take();
            let Some(s) = st.stacks.get_mut(&input.stack_name) else {
                return Err(stack_does_not_exist(&input.stack_name));
            };
            let Some(cs) = s
                .change_sets
                .iter()
                .find(|c| c.id == input.change_set_name || c.name == input.change_set_name)
                .cloned()
            else {
                return Err(AwsError::Service {
                    code: "ChangeSetNotFound".into(),
                    message: format!("ChangeSet [{}] does not exist", input.change_set_name),
                });
            };
            let verb = if cs.change_set_type == "CREATE" {
                "CREATE"
            } else {
                "UPDATE"
            };
            let name = input.stack_name.clone();
            st.event(
                &name,
                &name,
                "AWS::CloudFormation::Stack",
                &format!("{verb}_IN_PROGRESS"),
                Some("User Initiated"),
            );
            for c in &cs.changes {
                let (p, done) = match c.action.as_str() {
                    "Remove" => ("DELETE_IN_PROGRESS", "DELETE_COMPLETE"),
                    "Add" => ("CREATE_IN_PROGRESS", "CREATE_COMPLETE"),
                    _ => ("UPDATE_IN_PROGRESS", "UPDATE_COMPLETE"),
                };
                st.event(&name, &c.logical_resource_id, &c.resource_type, p, None);
                if fail.is_none() {
                    st.event(&name, &c.logical_resource_id, &c.resource_type, done, None);
                }
            }
            let final_status = match &fail {
                Some((status, reason)) => {
                    st.event(
                        &name,
                        &name,
                        "AWS::CloudFormation::Stack",
                        status,
                        Some(reason),
                    );
                    status.clone()
                }
                None => {
                    let s = format!("{verb}_COMPLETE");
                    st.event(&name, &name, "AWS::CloudFormation::Stack", &s, None);
                    s
                }
            };
            let s = st.stacks.get_mut(&name).expect("checked above");
            s.stack.stack_status = final_status;
            s.stack.stack_status_reason = fail.map(|(_, r)| r);
            if s.stack.stack_status.ends_with("_COMPLETE")
                && !s.stack.stack_status.contains("ROLLBACK")
            {
                s.parameters = template_parameters(&cs.template);
                if s.stack.outputs.is_none() {
                    s.stack.outputs = Some(template_outputs(&name, &cs.template));
                }
                s.template = Some(cs.template);
            }
            s.change_sets.clear();
            Ok(())
        })
    }

    fn describe_stack_events<'a>(
        &'a self,
        stack_name: &'a str,
        next_token: Option<&'a str>,
    ) -> BoxFuture<'a, Result<StackEventsPage, AwsError>> {
        Box::pin(async move {
            let mut st = self.lock();
            st.log(
                "DescribeStackEvents",
                serde_json::json!({ "StackName": stack_name, "NextToken": next_token }),
            );
            let s = st
                .stacks
                .get(stack_name)
                .ok_or_else(|| stack_does_not_exist(stack_name))?;
            let mut events = s.events.clone();
            events.reverse();
            Ok(StackEventsPage {
                stack_events: events,
                next_token: None,
            })
        })
    }

    fn delete_stack(&self, input: DeleteStackInput) -> BoxFuture<'_, Result<(), AwsError>> {
        Box::pin(async move {
            let mut st = self.lock();
            st.log("DeleteStack", to_value(&input));
            st.stacks.remove(&input.stack_name);
            Ok(())
        })
    }

    fn rollback_stack<'a>(&'a self, stack_name: &'a str) -> BoxFuture<'a, Result<(), AwsError>> {
        Box::pin(async move {
            let mut st = self.lock();
            st.log(
                "RollbackStack",
                serde_json::json!({ "StackName": stack_name }),
            );
            match st.stacks.get_mut(stack_name) {
                Some(s) => {
                    s.stack.stack_status = "UPDATE_ROLLBACK_COMPLETE".into();
                    Ok(())
                }
                None => Err(stack_does_not_exist(stack_name)),
            }
        })
    }

    fn get_template<'a>(
        &'a self,
        stack_name: &'a str,
        stage: &'a str,
        change_set_name: Option<&'a str>,
    ) -> BoxFuture<'a, Result<String, AwsError>> {
        Box::pin(async move {
            let mut st = self.lock();
            st.log(
                "GetTemplate",
                serde_json::json!({ "StackName": stack_name, "TemplateStage": stage, "ChangeSetName": change_set_name }),
            );
            let s = st
                .stacks
                .get(stack_name)
                .ok_or_else(|| stack_does_not_exist(stack_name))?;
            Ok(match change_set_name {
                Some(n) => s
                    .change_sets
                    .iter()
                    .find(|c| c.name == n)
                    .map(|c| c.template.clone())
                    .unwrap_or_default(),
                None => s.template.clone().unwrap_or_default(),
            })
        })
    }

    fn list_change_sets<'a>(
        &'a self,
        stack_name: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ChangeSetSummary>, AwsError>> {
        Box::pin(async move {
            let mut st = self.lock();
            st.log(
                "ListChangeSets",
                serde_json::json!({ "StackName": stack_name }),
            );
            let s = st
                .stacks
                .get(stack_name)
                .ok_or_else(|| stack_does_not_exist(stack_name))?;
            Ok(s.change_sets
                .iter()
                .map(|c| ChangeSetSummary {
                    change_set_name: c.name.clone(),
                })
                .collect())
        })
    }
}

// ---------------------------------------------------------------------------------------
// Replay.

/// One recorded exchange: the operation, the request fields that must match (a subset of
/// the request JSON; a field set to `"<any>"` matches any value), and either the response
/// JSON or an error.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Exchange {
    pub operation: String,
    #[serde(default)]
    pub request: Value,
    #[serde(default)]
    pub response: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RecordedError>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct RecordedError {
    pub code: String,
    pub message: String,
}

/// A recording: the exchanges in call order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Recording {
    #[serde(default)]
    pub description: String,
    pub exchanges: Vec<Exchange>,
}

/// Whether `actual` contains everything `expected` names (objects by key, arrays
/// element-wise and of equal length, `"<any>"` as a wildcard).
pub fn json_subset(expected: &Value, actual: &Value) -> bool {
    match (expected, actual) {
        (Value::String(s), _) if s == "<any>" => !actual.is_null(),
        (Value::Object(e), Value::Object(a)) => e.iter().all(|(k, ev)| {
            a.get(k).is_some_and(|av| json_subset(ev, av)) || (ev.is_null() && !a.contains_key(k))
        }),
        (Value::Array(e), Value::Array(a)) => {
            e.len() == a.len() && e.iter().zip(a).all(|(x, y)| json_subset(x, y))
        }
        _ => expected == actual,
    }
}

/// Replays a [`Recording`]: each call must be the next exchange's operation and match its
/// request subset. A mismatch is answered with a `ReplayMismatch` error naming both sides
/// and is kept for [`Self::finish`].
#[derive(Debug)]
pub struct ReplayCloudFormation {
    queue: Mutex<VecDeque<Exchange>>,
    errors: Mutex<Vec<String>>,
}

impl ReplayCloudFormation {
    pub fn new(recording: Recording) -> Self {
        ReplayCloudFormation {
            queue: Mutex::new(recording.exchanges.into()),
            errors: Mutex::new(Vec::new()),
        }
    }

    pub fn from_json(text: &str) -> Result<Self, serde_json::Error> {
        Ok(Self::new(serde_json::from_str(text)?))
    }

    /// `Ok` when every exchange was used and every request matched.
    pub fn finish(&self) -> Result<(), String> {
        let errors = self.errors.lock().unwrap_or_else(|e| e.into_inner());
        let left = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if !errors.is_empty() {
            return Err(errors.join("\n"));
        }
        if !left.is_empty() {
            return Err(format!(
                "{} recorded exchange(s) not used, next: {}",
                left.len(),
                left[0].operation
            ));
        }
        Ok(())
    }

    fn call<T: DeserializeOwned>(&self, op: &str, request: Value) -> Result<T, AwsError> {
        let next = self
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front();
        let mismatch = |msg: String| {
            self.errors
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(msg.clone());
            AwsError::Service {
                code: "ReplayMismatch".into(),
                message: msg,
            }
        };
        let Some(ex) = next else {
            return Err(mismatch(format!(
                "unexpected {op} {request} after the recording ended"
            )));
        };
        if ex.operation != op || !json_subset(&ex.request, &request) {
            return Err(mismatch(format!(
                "expected {} {}, got {op} {request}",
                ex.operation, ex.request
            )));
        }
        if let Some(e) = ex.error {
            return Err(AwsError::Service {
                code: e.code,
                message: e.message,
            });
        }
        serde_json::from_value(ex.response)
            .map_err(|e| mismatch(format!("bad recorded {op} response: {e}")))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct StacksResponse {
    #[serde(default)]
    stacks: Vec<Stack>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SummaryResponse {
    #[serde(default)]
    parameters: Vec<SummaryParameter>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SummaryParameter {
    parameter_key: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct TemplateResponse {
    #[serde(default)]
    template_body: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SummariesResponse {
    #[serde(default)]
    summaries: Vec<ChangeSetSummary>,
}

impl CloudFormationApi for ReplayCloudFormation {
    fn describe_stacks<'a>(
        &'a self,
        stack_name: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Stack>, AwsError>> {
        Box::pin(async move {
            self.call::<StacksResponse>(
                "DescribeStacks",
                serde_json::json!({ "StackName": stack_name }),
            )
            .map(|r| r.stacks)
        })
    }

    fn get_template_summary<'a>(
        &'a self,
        stack_name: &'a str,
    ) -> BoxFuture<'a, Result<Vec<String>, AwsError>> {
        Box::pin(async move {
            self.call::<SummaryResponse>(
                "GetTemplateSummary",
                serde_json::json!({ "StackName": stack_name }),
            )
            .map(|r| r.parameters.into_iter().map(|p| p.parameter_key).collect())
        })
    }

    fn create_change_set(
        &self,
        input: CreateChangeSetInput,
    ) -> BoxFuture<'_, Result<CreateChangeSetOutput, AwsError>> {
        Box::pin(async move { self.call("CreateChangeSet", to_value(&input)) })
    }

    fn describe_change_set<'a>(
        &'a self,
        change_set_name: &'a str,
        stack_name: &'a str,
        next_token: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ChangeSetDescription, AwsError>> {
        Box::pin(async move {
            let mut req =
                serde_json::json!({ "ChangeSetName": change_set_name, "StackName": stack_name });
            if let Some(t) = next_token {
                req["NextToken"] = Value::String(t.to_string());
            }
            self.call("DescribeChangeSet", req)
        })
    }

    fn execute_change_set(
        &self,
        input: ExecuteChangeSetInput,
    ) -> BoxFuture<'_, Result<(), AwsError>> {
        Box::pin(async move {
            self.call::<Value>("ExecuteChangeSet", to_value(&input))
                .map(|_| ())
        })
    }

    fn describe_stack_events<'a>(
        &'a self,
        stack_name: &'a str,
        next_token: Option<&'a str>,
    ) -> BoxFuture<'a, Result<StackEventsPage, AwsError>> {
        Box::pin(async move {
            let mut req = serde_json::json!({ "StackName": stack_name });
            if let Some(t) = next_token {
                req["NextToken"] = Value::String(t.to_string());
            }
            self.call("DescribeStackEvents", req)
        })
    }

    fn delete_stack(&self, input: DeleteStackInput) -> BoxFuture<'_, Result<(), AwsError>> {
        Box::pin(async move {
            self.call::<Value>("DeleteStack", to_value(&input))
                .map(|_| ())
        })
    }

    fn rollback_stack<'a>(&'a self, stack_name: &'a str) -> BoxFuture<'a, Result<(), AwsError>> {
        Box::pin(async move {
            self.call::<Value>(
                "RollbackStack",
                serde_json::json!({ "StackName": stack_name }),
            )
            .map(|_| ())
        })
    }

    fn get_template<'a>(
        &'a self,
        stack_name: &'a str,
        stage: &'a str,
        change_set_name: Option<&'a str>,
    ) -> BoxFuture<'a, Result<String, AwsError>> {
        Box::pin(async move {
            let mut req = serde_json::json!({ "StackName": stack_name, "TemplateStage": stage });
            if let Some(c) = change_set_name {
                req["ChangeSetName"] = Value::String(c.to_string());
            }
            self.call::<TemplateResponse>("GetTemplate", req)
                .map(|r| r.template_body)
        })
    }

    fn list_change_sets<'a>(
        &'a self,
        stack_name: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ChangeSetSummary>, AwsError>> {
        Box::pin(async move {
            self.call::<SummariesResponse>(
                "ListChangeSets",
                serde_json::json!({ "StackName": stack_name }),
            )
            .map(|r| r.summaries)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn subset_matching() {
        assert!(json_subset(&json!({"A": 1}), &json!({"A": 1, "B": 2})));
        assert!(!json_subset(&json!({"A": 1}), &json!({"A": 2})));
        assert!(json_subset(&json!({"A": "<any>"}), &json!({"A": "x"})));
        assert!(!json_subset(&json!({"A": "<any>"}), &json!({})));
        assert!(json_subset(&json!({"A": null}), &json!({})));
        assert!(!json_subset(&json!([1]), &json!([1, 2])));
    }

    #[test]
    fn yaml_resources_are_listed() {
        let t = "Resources:\n  A:\n    Type: AWS::S3::Bucket\n  B:\n    Type: AWS::SNS::Topic\nOutputs: {}\n";
        let r = resources_of(t);
        assert_eq!(r.keys().collect::<Vec<_>>(), ["A", "B"]);
        assert!(r["A"].starts_with("AWS::S3::Bucket\u{0}"));
    }
}
