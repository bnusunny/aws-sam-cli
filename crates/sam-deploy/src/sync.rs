//! Library side of `sam sync`'s infra sync (upstream `samcli/lib/sync/infra_sync_executor.py`,
//! `DeployContext.deploy(use_changeset=False)` and `Deployer.sync`): the packaged template
//! goes to CloudFormation with `CreateStack` / `UpdateStack` directly (no change set), then
//! the stack events are followed as `sam deploy` does.
//!
//! Packaging is [`crate::package()`]; the event wait, outputs and `has_stack` are the
//! [`Deployer`]'s. Only the direct stack calls are SDK calls here, because the shared
//! `CloudFormationApi` trait has no `CreateStack` / `UpdateStack`.

use std::collections::BTreeMap;
use std::sync::Arc;

use aws_sdk_cloudformation as cfn;
use cfn::error::ProvideErrorMetadata;
use indexmap::IndexMap;
use serde_json::{json, Map, Value};

use sam_common::aws::cloudformation::{CloudFormationApi, Parameter};

use crate::deploy::{hide_noecho_parameter_overrides, merge_parameters};
use crate::deployer::{Deployer, FailureMode};
use crate::error::{client_error, DeployError, Result};
use crate::paths::parse_s3_url;
use crate::uploaders::{object_name, S3Uploader};
use crate::{archive, package};
use sam_common::console::Console;

/// `SYNC_INFO_TEXT`.
pub const SYNC_INFO_TEXT: &str = "\nThe SAM CLI will use the AWS Lambda, Amazon API Gateway, and AWS StepFunctions APIs to upload your code without \nperforming a CloudFormation deployment. This will cause drift in your CloudFormation stack. \n**The sync command should only be used against a development stack**.\n";
/// `SYNC_CONFIRMATION_TEXT`.
pub const SYNC_CONFIRMATION_TEXT: &str = "\nConfirm that you are synchronizing a development stack.\n\nEnter Y to proceed with the command, or enter N to cancel:\n";
/// `DEFAULT_CAPABILITIES` of `sam sync`.
pub const DEFAULT_CAPABILITIES: &[&str] = &["CAPABILITY_NAMED_IAM", "CAPABILITY_AUTO_EXPAND"];

const MAX_TEMPLATE_SIZE: usize = 51200;

/// What the `DeployContext` of `sam sync` is built with.
#[derive(Debug, Clone, Default)]
pub struct InfraDeployOptions {
    /// The packaged template.
    pub template_file: String,
    pub stack_name: String,
    pub s3_bucket: Option<String>,
    pub s3_prefix: Option<String>,
    pub kms_key_id: Option<String>,
    pub image_repository: Option<String>,
    pub image_repositories: BTreeMap<String, String>,
    pub parameter_overrides: IndexMap<String, String>,
    pub capabilities: Option<Vec<String>>,
    pub role_arn: Option<String>,
    pub notification_arns: Option<Vec<String>>,
    pub tags: IndexMap<String, String>,
    pub region: Option<String>,
    pub express: bool,
    /// `SAM_CLI_POLL_DELAY` as sync reads it (default 0.5 s).
    pub poll_delay: f64,
}

/// The clients the infra sync needs.
pub struct SyncClients {
    pub package: package::Clients,
    pub cloudformation: Arc<dyn CloudFormationApi>,
    /// For `CreateStack` / `UpdateStack`.
    pub sdk_cloudformation: cfn::Client,
}

/// A CloudFormation SDK client from the default chain (`--region`, `--profile`).
pub async fn sdk_cloudformation(region: Option<String>, profile: Option<String>) -> cfn::Client {
    cfn::Client::new(&crate::sdk::load_config(region, profile).await)
}

/// `SyncFlowFactory.load_physical_id_mapping` -> `get_resource_summaries`: the stack's
/// resources (`ListStackResources`, every page). `Ok(None)` when CloudFormation says the
/// stack does not exist (`ValidationError`); any other error is returned as
/// `<code>: <message>`.
pub async fn stack_resource_ids(
    client: &cfn::Client,
    stack_name: &str,
) -> std::result::Result<Option<Vec<(String, String)>>, String> {
    use cfn::error::ProvideErrorMetadata;
    let mut out = Vec::new();
    let mut pages = client
        .list_stack_resources()
        .stack_name(stack_name)
        .into_paginator()
        .send();
    while let Some(page) = pages.next().await {
        match page {
            Ok(p) => out.extend(p.stack_resource_summaries().iter().map(|s| {
                (
                    s.logical_resource_id().unwrap_or_default().to_owned(),
                    s.physical_resource_id().unwrap_or_default().to_owned(),
                )
            })),
            Err(e) if e.code() == Some("ValidationError") => return Ok(None),
            Err(e) => {
                return Err(format!(
                    "{}: {}",
                    e.code().unwrap_or("Unknown"),
                    e.message().unwrap_or_default()
                ))
            }
        }
    }
    Ok(Some(out))
}

/// `SAM_CLI_POLL_DELAY` as `sam sync` reads it: a positive float, else 0.5.
pub fn poll_delay_from_env() -> f64 {
    std::env::var("SAM_CLI_POLL_DELAY")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|d| *d > 0.0)
        .unwrap_or(0.5)
}

/// `print_deploy_args(..., use_changeset=False, ...)` as sync calls it (no "Confirm
/// changeset" line; signing profiles `None`).
fn print_sync_deploy_args(
    console: &Console,
    opts: &InfraDeployOptions,
    shown: &IndexMap<String, String>,
) {
    let py_json =
        |v: &Value| sam_template::pyjson::dumps(v, &sam_template::pyjson::DumpOptions::default());
    console.echo("\n\tDeploying with following values\n\t===============================");
    console.echo(&format!(
        "\tStack name                   : {}",
        opts.stack_name
    ));
    console.echo(&format!(
        "\tRegion                       : {}",
        opts.region.as_deref().unwrap_or("None")
    ));
    console.echo("\tDisable rollback             : False");
    let repo = if !opts.image_repositories.is_empty() {
        Some(sam_template::pyjson::dumps(
            &json!(opts.image_repositories),
            &sam_template::pyjson::DumpOptions::indented(4),
        ))
    } else {
        opts.image_repository.clone().filter(|r| !r.is_empty())
    };
    if let Some(text) = repo {
        let msg = "Deployment image repository  : ";
        let prefix = " ".repeat(msg.len() + 8);
        console.echo(&format!("\t{msg}"));
        let indented: String = text
            .split_inclusive('\n')
            .map(|l| {
                if l.trim().is_empty() {
                    l.to_string()
                } else {
                    format!("{prefix}{l}")
                }
            })
            .collect();
        console.echo(&indented);
    }
    console.echo(&format!(
        "\tDeployment s3 bucket         : {}",
        opts.s3_bucket.as_deref().unwrap_or("None")
    ));
    console.echo(&format!(
        "\tCapabilities                 : {}",
        py_json(
            &opts
                .capabilities
                .as_ref()
                .map(|c| json!(c))
                .unwrap_or(Value::Null)
        )
    ));
    let params: Map<String, Value> = shown
        .iter()
        .map(|(k, v)| (k.clone(), Value::String(v.clone())))
        .collect();
    console.echo(&format!(
        "\tParameter overrides          : {}",
        py_json(&Value::Object(params))
    ));
    console.echo("\tSigning Profiles             : null");
    console.echo("\nInitiating deployment\n=====================\n");
}

/// botocore's `str(ClientError)` for an SDK error.
fn sdk_error<E: ProvideErrorMetadata + std::fmt::Display>(op: &str, e: &E) -> String {
    match (e.code(), e.message()) {
        (Some(code), msg) => format!(
            "An error occurred ({code}) when calling the {op} operation: {}",
            msg.unwrap_or("Unknown")
        ),
        _ => e.to_string(),
    }
}

fn sdk_parameters(ps: &[Parameter]) -> Vec<cfn::types::Parameter> {
    ps.iter()
        .map(|p| {
            cfn::types::Parameter::builder()
                .parameter_key(&p.parameter_key)
                .set_parameter_value(p.parameter_value.clone())
                .set_use_previous_value(p.use_previous_value)
                .build()
        })
        .collect()
}

/// `DeployContext.run()` + `deploy(use_changeset=False)` for `sam sync`.
pub async fn deploy_infra(
    opts: &InfraDeployOptions,
    clients: &SyncClients,
    console: &Console,
) -> Result<()> {
    let stack_name = opts.stack_name.as_str();
    let template_str = std::fs::read_to_string(&opts.template_file)?;
    let template =
        match sam_template::yaml::load_template(&template_str, sam_template::LoadMode::Cli) {
            Ok(Value::Object(m)) => m,
            _ => {
                return Err(DeployError::DeployFailed {
                    stack_name: stack_name.into(),
                    msg: format!("{} not in required format", opts.template_file),
                })
            }
        };
    let parameters = merge_parameters(&template, &opts.parameter_overrides);
    if template_str.len() > MAX_TEMPLATE_SIZE && opts.s3_bucket.is_none() {
        return Err(DeployError::DeployBucketRequired);
    }
    let s3_uploader = opts.s3_bucket.as_ref().map(|b| {
        let mut u = S3Uploader::new(
            clients.package.s3.clone(),
            Some(b.clone()),
            opts.s3_prefix.clone(),
            console.clone(),
        );
        u.kms_key_id = opts.kms_key_id.clone();
        u.force_upload = true;
        u.no_progressbar = true;
        u
    });
    let mut deployer = Deployer::new(clients.cloudformation.clone(), console.clone());
    deployer.client_sleep = opts.poll_delay;
    let shown = hide_noecho_parameter_overrides(&template, &opts.parameter_overrides);
    print_sync_deploy_args(console, opts, &shown);
    // shortcut: the template's own resources (no Globals, nested stacks or intrinsics, unlike
    // deploy's `sam_providers::auth::auth_per_resource` over the resolved stacks); upgrade by
    // building the stacks as deploy does.
    let resources = template
        .get("Resources")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (resource, has_auth) in sam_providers::auth::auth_per_resources(&resources) {
        if !has_auth {
            console.echo(&format!("{resource} has no authentication."));
        }
    }
    let result = sync_stack(
        &deployer,
        clients,
        opts,
        &template_str,
        &parameters,
        s3_uploader.as_ref(),
    )
    .await;
    if let Err(e @ DeployError::DeployFailed { .. }) = &result {
        // `LOG.error(str(ex))` before the re-raise.
        console.info(&e.to_string());
    }
    result
}

/// `Deployer.sync`.
async fn sync_stack(
    deployer: &Deployer,
    clients: &SyncClients,
    opts: &InfraDeployOptions,
    template_str: &str,
    parameters: &[Parameter],
    s3_uploader: Option<&S3Uploader>,
) -> Result<()> {
    let stack_name = opts.stack_name.as_str();
    let failed = |msg: String| DeployError::DeployFailed {
        stack_name: stack_name.into(),
        msg,
    };
    let exists = deployer.has_stack(stack_name).await?;
    let parameters: Vec<Parameter> = if !exists {
        parameters
            .iter()
            .filter(|p| !p.use_previous_value.unwrap_or(false))
            .cloned()
            .collect()
    } else {
        let existing = clients
            .cloudformation
            .get_template_summary(stack_name)
            .await
            .map_err(|e| DeployError::User(client_error("GetTemplateSummary", &e)))?;
        parameters
            .iter()
            .filter(|p| {
                !(p.use_previous_value.unwrap_or(false) && !existing.contains(&p.parameter_key))
            })
            .cloned()
            .collect()
    };
    // `_process_kwargs`: the template goes through S3 when there is a bucket.
    let (body, url) = match s3_uploader {
        Some(u) => {
            let remote = object_name(&archive::md5_hex(template_str.as_bytes()), Some("template"));
            let uploaded = u
                .upload_bytes(template_str.as_bytes().to_vec(), &remote)
                .await?;
            let loc = parse_s3_url(&uploaded, true).ok_or_else(|| {
                DeployError::User(format!(
                    "URL given to the parse method is not a valid S3 url {uploaded}"
                ))
            })?;
            (
                None,
                Some(u.to_path_style_s3_url(&loc.key, loc.version.as_deref())),
            )
        }
        None => (Some(template_str.to_owned()), None),
    };
    let tags: Vec<cfn::types::Tag> = opts
        .tags
        .iter()
        .map(|(k, v)| cfn::types::Tag::builder().key(k).value(v).build())
        .collect();
    let deployment_config = opts.express.then(|| {
        cfn::types::DeploymentConfig::builder()
            .mode(cfn::types::DeploymentConfigMode::from("EXPRESS"))
            .disable_rollback(false)
            .build()
    });
    let sdk = &clients.sdk_cloudformation;
    let on_failure = FailureMode::Rollback;
    let msg = if exists {
        let marker = deployer.get_last_event_time(stack_name, 0).await;
        sdk.update_stack()
            .stack_name(stack_name)
            .set_template_body(body)
            .set_template_url(url)
            .set_parameters(Some(sdk_parameters(&parameters)))
            .set_tags(Some(tags))
            .set_deployment_config(deployment_config.clone())
            .set_disable_rollback(deployment_config.is_none().then_some(false))
            .set_capabilities(opts.capabilities.as_ref().map(|c| {
                c.iter()
                    .map(|s| cfn::types::Capability::from(s.as_str()))
                    .collect()
            }))
            .set_role_arn(opts.role_arn.clone())
            .set_notification_arns(opts.notification_arns.clone())
            .send()
            .await
            .map_err(|e| failed(sdk_error("UpdateStack", &e)))?;
        deployer
            .wait_for_execute(stack_name, "UPDATE", false, on_failure, marker, 60)
            .await?;
        "\nStack update succeeded. Sync infra completed.\n"
    } else {
        sdk.create_stack()
            .stack_name(stack_name)
            .set_template_body(body)
            .set_template_url(url)
            .set_parameters(Some(sdk_parameters(&parameters)))
            .set_tags(Some(tags))
            .set_deployment_config(deployment_config.clone())
            .set_on_failure(
                deployment_config
                    .is_none()
                    .then(|| cfn::types::OnFailure::from("ROLLBACK")),
            )
            .set_capabilities(opts.capabilities.as_ref().map(|c| {
                c.iter()
                    .map(|s| cfn::types::Capability::from(s.as_str()))
                    .collect()
            }))
            .set_role_arn(opts.role_arn.clone())
            .set_notification_arns(opts.notification_arns.clone())
            .send()
            .await
            .map_err(|e| failed(sdk_error("CreateStack", &e)))?;
        deployer
            .wait_for_execute(stack_name, "CREATE", false, on_failure, 0, 60)
            .await?;
        "\nStack creation succeeded. Sync infra completed.\n"
    };
    // `LOG.info(Colored().color_log(...))`: the rich log handler keeps the ANSI colors
    // even when stderr is not a terminal.
    deployer.console.info(&format!("\x1b[32m{msg}\x1b[0m"));
    if deployment_config.is_some() {
        deployer.console.info(
            "\x1b[33m\nSync completed with CloudFormation Express mode. Resources may still be stabilizing in the background.\n\x1b[0m",
        );
    }
    Ok(())
}

/// `GENERAL_REMOVAL_MAP` (code-syncable and nested-stack resources).
const GENERAL_REMOVAL_MAP: &[(&str, &[&str])] = &[
    ("AWS::Serverless::Function", &["CodeUri", "ImageUri"]),
    ("AWS::Serverless::LayerVersion", &["ContentUri"]),
    ("AWS::Lambda::LayerVersion", &["Content"]),
    ("AWS::Serverless::Api", &["DefinitionUri"]),
    ("AWS::ApiGateway::RestApi", &["BodyS3Location"]),
    ("AWS::Serverless::HttpApi", &["DefinitionUri"]),
    ("AWS::ApiGatewayV2::Api", &["BodyS3Location"]),
    ("AWS::Serverless::StateMachine", &["DefinitionUri"]),
    (
        "AWS::StepFunctions::StateMachine",
        &["DefinitionS3Location"],
    ),
    ("AWS::Serverless::Application", &["Location"]),
    ("AWS::CloudFormation::Stack", &["TemplateURL"]),
];
const LAMBDA_CODE_FIELDS: &[&str] = &["ImageUri", "S3Bucket", "S3Key", "S3ObjectVersion"];
const SYNCABLE_STACK_RESOURCES: &[&str] =
    &["AWS::Serverless::Application", "AWS::CloudFormation::Stack"];

fn removal_fields(ty: &str) -> &'static [&'static str] {
    GENERAL_REMOVAL_MAP
        .iter()
        .find(|(t, _)| *t == ty)
        .map(|(_, f)| *f)
        .unwrap_or(&[])
}

fn code_syncable(ty: &str) -> bool {
    ty == "AWS::Lambda::Function"
        || (!SYNCABLE_STACK_RESOURCES.contains(&ty) && !removal_fields(ty).is_empty())
}

/// `is_local_path`: a non-empty string that is not `s3://`, `http://` or `https://`.
fn is_local_path(v: Option<&Value>) -> bool {
    match v {
        Some(Value::String(s)) => {
            !s.is_empty()
                && !["s3://", "http://", "https://"]
                    .iter()
                    .any(|p| s.starts_with(p))
        }
        _ => false,
    }
}

/// `_sanitize_template` for regular resources: drops the code locations `sync --code`
/// handles and `Metadata.SamResourceId`; returns the resources it changed.
fn sanitize(
    template: &mut Value,
    linked: &std::collections::BTreeSet<String>,
    built: Option<&Value>,
) -> std::collections::BTreeSet<String> {
    let mut processed = std::collections::BTreeSet::new();
    let Some(resources) = template.get_mut("Resources").and_then(Value::as_object_mut) else {
        return processed;
    };
    for (lid, r) in resources.iter_mut() {
        let ty = r
            .get("Type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let built_r = built
            .and_then(|b| b.get("Resources"))
            .and_then(|b| b.get(lid));
        let built_prop = |f: &str| {
            built_r
                .and_then(|b| b.get("Properties"))
                .and_then(|p| p.get(f))
        };
        if ty == "AWS::Lambda::Function" {
            let built_code = built_prop("Code");
            for f in LAMBDA_CODE_FIELDS {
                let local =
                    matches!(built_code, Some(Value::Object(c)) if is_local_path(c.get(*f)));
                if local || linked.contains(lid) {
                    if let Some(c) = r
                        .pointer_mut("/Properties/Code")
                        .and_then(Value::as_object_mut)
                    {
                        c.shift_remove(*f);
                    }
                    processed.insert(lid.clone());
                }
                if matches!(built_code, Some(Value::String(_))) && is_local_path(built_code) {
                    if let Some(c) = r
                        .pointer_mut("/Properties/Code")
                        .and_then(Value::as_object_mut)
                    {
                        c.shift_remove("S3Bucket");
                        c.shift_remove("S3Key");
                    }
                    processed.insert(lid.clone());
                }
            }
        } else if code_syncable(&ty) {
            for f in removal_fields(&ty) {
                if is_local_path(built_prop(f)) || linked.contains(lid) {
                    if let Some(p) = r.get_mut("Properties").and_then(Value::as_object_mut) {
                        p.shift_remove(*f);
                    }
                    processed.insert(lid.clone());
                }
            }
        }
        if let Some(m) = r.get_mut("Metadata").and_then(Value::as_object_mut) {
            m.shift_remove("SamResourceId");
        }
        let empty = match r.get("Metadata") {
            None | Some(Value::Null) => true,
            Some(Value::Object(m)) => m.is_empty(),
            Some(Value::Array(a)) => a.is_empty(),
            Some(Value::String(s)) => s.is_empty(),
            Some(_) => false,
        };
        if empty {
            if let Some(o) = r.as_object_mut() {
                o.shift_remove("Metadata");
            }
        }
    }
    processed
}

/// What `_auto_skip_infra_sync` decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoSkip {
    /// Run the infra sync.
    InfraSync,
    /// Templates equal: skip the deploy; these resources need a code sync.
    Skip { code_sync_resources: Vec<String> },
}

/// `InfraSyncExecutor._auto_skip_infra_sync` for the root stack. shortcut: a template
/// with nested stacks (`AWS::Serverless::Application`, `AWS::CloudFormation::Stack`) is
/// always infra-synced (upstream compares the child templates recursively).
pub async fn auto_skip_infra_sync(
    clients: &SyncClients,
    packaged_template: &str,
    built_template: &str,
    stack_name: &str,
    parameter_overrides: &IndexMap<String, String>,
) -> AutoSkip {
    let load = |p: &str| {
        std::fs::read_to_string(p)
            .ok()
            .and_then(|t| sam_template::yaml::load_template(&t, sam_template::LoadMode::Cli).ok())
            .filter(|v| v.as_object().is_some_and(|o| !o.is_empty()))
    };
    let (Some(current), Some(built)) = (load(packaged_template), load(built_template)) else {
        return AutoSkip::InfraSync;
    };
    let Ok(last_str) = clients
        .cloudformation
        .get_template(stack_name, "Original", None)
        .await
    else {
        return AutoSkip::InfraSync;
    };
    let Ok(last) = sam_template::yaml::load_template(&last_str, sam_template::LoadMode::Cli) else {
        return AutoSkip::InfraSync;
    };
    let mut cur_s = current.clone();
    let mut last_s = last.clone();
    let processed = sanitize(&mut cur_s, &Default::default(), Some(&built));
    sanitize(&mut last_s, &processed, None);
    if cur_s != last_s {
        return AutoSkip::InfraSync;
    }
    // `_param_overrides_subset_of_stack_params`.
    let Ok(described) = clients
        .sdk_cloudformation
        .describe_stacks()
        .stack_name(stack_name)
        .send()
        .await
    else {
        return AutoSkip::InfraSync;
    };
    let params: BTreeMap<String, String> = described
        .stacks()
        .first()
        .map(|s| {
            s.parameters()
                .iter()
                .map(|p| {
                    (
                        p.parameter_key().unwrap_or_default().to_owned(),
                        p.parameter_value().unwrap_or_default().to_owned(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    if parameter_overrides
        .iter()
        .any(|(k, v)| params.get(k) != Some(v))
    {
        return AutoSkip::InfraSync;
    }
    let mut code_sync_resources = Vec::new();
    for (lid, r) in current
        .get("Resources")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        if lid.starts_with("Fn::ForEach::") {
            continue;
        }
        let ty = r.get("Type").and_then(Value::as_str).unwrap_or("");
        if SYNCABLE_STACK_RESOURCES.contains(&ty) {
            return AutoSkip::InfraSync;
        }
        if !code_syncable(ty) {
            continue;
        }
        let prop = |t: &Value, f: &str| {
            t.pointer(&format!("/Resources/{lid}/Properties/{f}"))
                .cloned()
        };
        let fields: &[&str] = if ty == "AWS::Lambda::Function" {
            &["Code"]
        } else {
            removal_fields(ty)
        };
        if fields.iter().any(|f| prop(&current, f) != prop(&last, f)) {
            code_sync_resources.push(lid.clone());
        }
    }
    // LANGEXT: _detect_foreach_code_changes (expand Fn::ForEach in both templates).
    AutoSkip::Skip {
        code_sync_resources,
    }
}

/// `AUTO_INFRA_SYNC_DAYS`.
pub const AUTO_INFRA_SYNC_DAYS: i64 = 7;

/// `SyncContext`'s state file (`<build dir>/../sync.toml`): the dependency-layer setting,
/// the last infra sync time, and each code-synced resource's hash and sync time
/// (`[resource_sync_states.<id>]`, `/` in an id written as `-`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SyncState {
    pub dependency_layer: bool,
    /// Epoch seconds (`datetime.timestamp()`).
    pub latest_infra_sync_time: Option<f64>,
    /// Resource id -> (hash, sync time in epoch seconds), in file order.
    resource_sync_states: IndexMap<String, (String, f64)>,
}

impl SyncState {
    pub fn new(dependency_layer: bool) -> Self {
        SyncState {
            dependency_layer,
            ..Default::default()
        }
    }

    /// `_read`: the previous state, if the file exists and has one.
    pub fn read(path: &std::path::Path) -> Option<SyncState> {
        let text = std::fs::read_to_string(path).ok()?;
        let mut st = SyncState::default();
        let mut section = "";
        let mut any = false;
        // The `[resource_sync_states.<id>]` table being read: (id, hash, time).
        let mut current: Option<(String, Option<String>, Option<f64>)> = None;
        let flush = |st: &mut SyncState, c: Option<(String, Option<String>, Option<f64>)>| {
            // `_toml_document_to_sync_state`: a state whose time does not parse is dropped.
            if let Some((id, hash, Some(t))) = c {
                st.resource_sync_states
                    .insert(id.replace('-', "/"), (hash.unwrap_or_default(), t));
            }
        };
        for line in text.lines() {
            let t = line.trim();
            if t.starts_with('[') {
                flush(&mut st, current.take());
                let header = t.trim_start_matches('[').trim_end_matches(']').trim();
                section = if header == "sync_state" {
                    "sync_state"
                } else if header == "resource_sync_states" {
                    any = true;
                    "resources"
                } else if let Some(id) = header.strip_prefix("resource_sync_states.") {
                    any = true;
                    current = Some((id.trim_matches('"').to_owned(), None, None));
                    "resources"
                } else {
                    ""
                };
                continue;
            }
            let Some((k, v)) = t.split_once('=') else {
                continue;
            };
            let v = v.trim().trim_matches('"');
            match section {
                "sync_state" => match k.trim() {
                    "dependency_layer" => {
                        any = true;
                        st.dependency_layer = v == "true";
                    }
                    "latest_infra_sync_time" => {
                        any = true;
                        // `_parse_time_from_toml`: epoch seconds, or the legacy ISO
                        // format (naive times are UTC); anything else is unknown.
                        // shortcut: upstream's "Failed to parse timestamp" warning
                        // (it names Python's parse error) is not printed.
                        st.latest_infra_sync_time =
                            v.parse::<f64>().ok().or_else(|| parse_iso_utc(v));
                    }
                    _ => {}
                },
                "resources" => {
                    if let Some(c) = current.as_mut() {
                        match k.trim() {
                            "hash" => c.1 = Some(v.to_owned()),
                            "sync_time" => c.2 = v.parse::<f64>().ok().or_else(|| parse_iso_utc(v)),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        flush(&mut st, current.take());
        any.then_some(st)
    }

    /// `_write` (tomlkit layout: an empty `[resource_sync_states]`, else one sub-table per
    /// resource).
    pub fn write(&self, path: &std::path::Path) -> std::io::Result<()> {
        let mut out =
            String::from("# This file is auto generated by SAM CLI sync command\n\n[sync_state]\n");
        out.push_str(&format!(
            "dependency_layer = {}\n",
            if self.dependency_layer {
                "true"
            } else {
                "false"
            }
        ));
        if let Some(t) = self.latest_infra_sync_time {
            out.push_str(&format!("latest_infra_sync_time = {}\n", py_float(t)));
        }
        if self.resource_sync_states.is_empty() {
            out.push_str("\n[resource_sync_states]\n");
        }
        for (id, (hash, t)) in &self.resource_sync_states {
            out.push_str(&format!(
                "\n[resource_sync_states.{}]\nhash = \"{hash}\"\nsync_time = {}\n",
                id.replace('/', "-"),
                py_float(*t)
            ));
        }
        std::fs::write(path, out)
    }

    /// `get_resource_latest_sync_hash`.
    pub fn resource_hash(&self, id: &str) -> Option<&str> {
        self.resource_sync_states.get(id).map(|(h, _)| h.as_str())
    }

    /// `update_resource_sync_state` (now).
    pub fn update_resource_sync_state(&mut self, id: &str, hash: &str) {
        self.resource_sync_states
            .insert(id.to_owned(), (hash.to_owned(), now_secs()));
    }

    /// `update_infra_sync_time` (now).
    pub fn update_infra_sync_time(&mut self) {
        self.latest_infra_sync_time = Some(now_secs());
    }

    /// Whole days since the last infra sync (`timedelta.days`), 0 when unknown.
    pub fn days_since_last_infra_sync(&self) -> i64 {
        let Some(t) = self.latest_infra_sync_time else {
            return 0;
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or_default();
        ((now - t) / 86_400.0).floor() as i64
    }
}

/// `datetime.fromisoformat(v)` (a trailing `Z` read as `+00:00`; a naive time is UTC) as
/// epoch seconds: `YYYY-MM-DD[(T| )HH:MM[:SS[.f...]]][Z|±HH[:]MM]`, also a bare TOML
/// datetime. `None` when it does not parse.
fn parse_iso_utc(v: &str) -> Option<f64> {
    let num = |s: &str| -> Option<i64> {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse().ok())
            .flatten()
    };
    let (date, rest) = if v.len() > 10 {
        v.split_at(10)
    } else {
        (v, "")
    };
    let mut d = date.split('-');
    let (y, m, day) = (num(d.next()?)?, num(d.next()?)?, num(d.next()?)?);
    if d.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&day) {
        return None;
    }
    let mut secs = 0.0;
    let mut offset = 0i64;
    if !rest.is_empty() {
        let rest = rest.strip_prefix(['T', ' '])?;
        let (time, off) = match rest.find(['Z', '+', '-']) {
            Some(i) => rest.split_at(i),
            None => (rest, ""),
        };
        let (hms, frac) = time.split_once('.').unwrap_or((time, ""));
        let mut t = hms.split(':');
        let h = num(t.next()?)?;
        let mi = t.next().map(num).unwrap_or(Some(0))?;
        let s = t.next().map(num).unwrap_or(Some(0))?;
        if t.next().is_some() || h > 23 || mi > 59 || s > 59 {
            return None;
        }
        secs = (h * 3600 + mi * 60 + s) as f64;
        if !frac.is_empty() {
            num(frac)?;
            secs += format!("0.{frac}").parse::<f64>().ok()?;
        }
        match off {
            "" | "Z" => {}
            o => {
                let sign = if o.starts_with('-') { -1 } else { 1 };
                let o = o[1..].replace(':', "");
                if o.len() != 4 {
                    return None;
                }
                offset = sign * (num(&o[..2])? * 3600 + num(&o[2..])? * 60);
            }
        }
    }
    // Days from 1970-01-01 (Hinnant's days_from_civil).
    let yy = if m <= 2 { y - 1 } else { y };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + day - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    Some((days * 86_400 - offset) as f64 + secs)
}

/// Now, in epoch seconds with microseconds (`datetime.now().timestamp()`).
fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as f64 / 1e6)
        .unwrap_or_default()
}

/// `repr(float)` for a timestamp (always with a fractional part).
fn py_float(f: f64) -> String {
    let s = format!("{f}");
    if s.contains('.') || s.contains('e') {
        s
    } else {
        format!("{s}.0")
    }
}

/// `GlobalConfig` accelerate opt-in: `md5(template_file + stack_name)` in
/// `<config_dir>/metadata.json` `accelerateOptInStacks`.
pub fn is_accelerate_opt_in_stack(
    config_dir: &std::path::Path,
    template: &str,
    stack: &str,
) -> bool {
    let key = archive::md5_hex(format!("{template}{stack}").as_bytes());
    read_global_config(config_dir)["accelerateOptInStacks"]
        .as_array()
        .is_some_and(|a| a.iter().any(|v| v == key.as_str()))
}

/// `set_accelerate_opt_in_stack`.
pub fn set_accelerate_opt_in_stack(config_dir: &std::path::Path, template: &str, stack: &str) {
    let key = archive::md5_hex(format!("{template}{stack}").as_bytes());
    let mut cfg = read_global_config(config_dir);
    if !cfg.is_object() {
        cfg = json!({});
    }
    let mut list = cfg["accelerateOptInStacks"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    list.push(Value::String(key));
    cfg["accelerateOptInStacks"] = Value::Array(list);
    let text = sam_template::pyjson::dumps(&cfg, &sam_template::pyjson::DumpOptions::indented(4));
    let _ = std::fs::create_dir_all(config_dir);
    let _ = std::fs::write(config_dir.join("metadata.json"), text);
}

/// `GlobalConfig.config_dir`: `__SAM_CLI_APP_DIR`, else `~/.aws-sam`.
pub fn global_config_dir() -> std::path::PathBuf {
    if let Some(d) = std::env::var_os("__SAM_CLI_APP_DIR") {
        return d.into();
    }
    std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_default()
        .join(".aws-sam")
}

/// `GlobalConfig.installation_id`: `installationId` from `<config_dir>/metadata.json`;
/// when there is none, a new `uuid4` is stored there and returned.
pub fn installation_id(config_dir: &std::path::Path) -> String {
    let mut cfg = read_global_config(config_dir);
    if let Some(id) = cfg["installationId"].as_str().filter(|s| !s.is_empty()) {
        return id.to_owned();
    }
    let id = crate::remote::invoke::uuid4();
    if !cfg.is_object() {
        cfg = json!({});
    }
    cfg["installationId"] = Value::String(id.clone());
    let text = sam_template::pyjson::dumps(&cfg, &sam_template::pyjson::DumpOptions::indented(4));
    // Upstream's set_value also ignores a write failure and returns the new id.
    let _ = std::fs::create_dir_all(config_dir);
    let _ = std::fs::write(config_dir.join("metadata.json"), text);
    id
}

fn read_global_config(config_dir: &std::path::Path) -> Value {
    std::fs::read_to_string(config_dir.join("metadata.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_state_round_trip() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("sync.toml");
        assert_eq!(SyncState::read(&p), None);
        let mut st = SyncState::new(false);
        st.latest_infra_sync_time = Some(1000000000.5);
        st.write(&p).unwrap();
        let back = SyncState::read(&p).unwrap();
        assert_eq!(back.latest_infra_sync_time, Some(1000000000.5));
        assert!(!back.dependency_layer);
        assert!(back.days_since_last_infra_sync() > 7);
        std::fs::write(
            &p,
            "[sync_state]\ndependency_layer = true\n\n[resource_sync_states]\n\n[resource_sync_states.Fn]\nhash = \"x\"\nsync_time = 1.0\n",
        )
        .unwrap();
        let mut st = SyncState::read(&p).unwrap();
        assert!(st.dependency_layer);
        assert_eq!(st.resource_hash("Fn"), Some("x"));
        st.update_resource_sync_state("Child/Fn", "y");
        st.write(&p).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("\n[resource_sync_states.Fn]\nhash = \"x\"\nsync_time = 1.0\n"));
        assert!(!text.contains("[resource_sync_states]\n"));
        let back = SyncState::read(&p).unwrap();
        assert_eq!(back.resource_hash("Child/Fn"), Some("y"));
    }

    #[test]
    fn legacy_iso_sync_times() {
        assert_eq!(parse_iso_utc("2001-09-09T01:46:40"), Some(1_000_000_000.0));
        assert_eq!(
            parse_iso_utc("2001-09-09 01:46:40.5Z"),
            Some(1_000_000_000.5)
        );
        assert_eq!(
            parse_iso_utc("2001-09-09T03:46:40.250000+02:00"),
            Some(1_000_000_000.25)
        );
        assert_eq!(parse_iso_utc("2001-09-09"), Some(999_993_600.0));
        assert_eq!(parse_iso_utc("yesterday"), None);
        assert_eq!(parse_iso_utc("2001-13-09T00:00:00"), None);
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("sync.toml");
        std::fs::write(
            &p,
            "[sync_state]\ndependency_layer = false\nlatest_infra_sync_time = \"2001-09-09T01:46:40.500000\"\n",
        )
        .unwrap();
        let st = SyncState::read(&p).unwrap();
        assert_eq!(st.latest_infra_sync_time, Some(1_000_000_000.5));
        assert!(st.days_since_last_infra_sync() > 7);
    }

    #[test]
    fn opt_in_round_trip() {
        let d = tempfile::tempdir().unwrap();
        assert!(!is_accelerate_opt_in_stack(d.path(), "/t.yaml", "s"));
        set_accelerate_opt_in_stack(d.path(), "/t.yaml", "s");
        assert!(is_accelerate_opt_in_stack(d.path(), "/t.yaml", "s"));
        assert!(!is_accelerate_opt_in_stack(d.path(), "/t.yaml", "other"));
    }
}
