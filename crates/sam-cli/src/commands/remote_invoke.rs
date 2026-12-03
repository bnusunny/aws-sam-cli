//! `sam remote invoke` (r7, upstream `samcli/commands/remote/invoke/cli.py`,
//! `samcli/commands/remote/remote_invoke_context.py`) over `sam_deploy::remote::invoke`.

use std::io::{Read, Write};

use indexmap::IndexMap;
use serde_json::Value;

use sam_deploy::remote::invoke::{self, InvokeInput, Out, Remote};
use sam_deploy::remote::test_event::SharedTestEvents;

use super::{common, user, CmdError, CmdResult};
use crate::params::Invocation;

/// What upstream's consumers and `LOG` write, as they write it.
pub(crate) fn emit(o: Out) {
    match o {
        Out::Stdout(s) => sam_common::console::stdout_write(&s),
        Out::Stderr(s) => {
            let mut w = std::io::stderr();
            let _ = w.write_all(s.as_bytes());
            let _ = w.flush();
        }
        Out::Info(s) => tracing::info!("{s}"),
        Out::Warn(s) => tracing::warn!("{s}"),
        Out::Error(s) => tracing::error!("{s}"),
        Out::Debug(s) => tracing::debug!("{s}"),
    }
}

/// The resource id argument.
pub(crate) fn resource_id(inv: &Invocation) -> Option<String> {
    inv.arguments
        .get("resource_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// `stack_name_or_resource_id_atleast_one_option_validation`.
pub(crate) fn require_target(stack: Option<&str>, resource: Option<&str>) -> CmdResult {
    if stack.is_none_or(str::is_empty) && resource.is_none() {
        return Err(CmdError::Usage(
            "At least 1 of --stack-name or --resource-id parameters should be provided.".into(),
        ));
    }
    Ok(())
}

/// The clients, or `no_region` (how the command words botocore's `NoRegionError`).
pub(crate) async fn remote(inv: &Invocation, no_region: &str) -> CmdResult<Remote> {
    let region = common::require_region(inv, no_region)?;
    let cfg = sam_deploy::sdk::load_config(Some(region), common::profile(inv)).await;
    Ok(Remote::from_config(&cfg))
}

/// `RemoteInvokeContext.__enter__` + the `resource_summary` check.
pub(crate) async fn resolve(
    r: &Remote,
    stack: Option<&str>,
    resource: Option<&str>,
) -> CmdResult<invoke::ResourceSummary> {
    match invoke::resolve(r, stack, resource, &mut emit).await {
        Ok(Some(s)) => Ok(s),
        Ok(None) => Err(user(invoke::missing_resource(stack, resource).0)),
        Err(e) => Err(user(e.0)),
    }
}

/// `--parameter` values (`RemoteInvokeBotoApiParameterType` + the merging callback).
fn parameters(inv: &Invocation) -> CmdResult<IndexMap<String, String>> {
    let raw: Vec<String> = match inv.get("parameter") {
        Value::Array(a) => a
            .iter()
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .collect(),
        Value::String(s) => vec![s.clone()],
        _ => Vec::new(),
    };
    let mut out = IndexMap::new();
    for v in raw {
        let Some((k, val)) = v.split_once('=') else {
            return Err(common::bad_parameter(
                inv,
                "parameter",
                "--parameter is not a valid format, it needs to be of the form parameter_key=parameter_value",
            ));
        };
        out.insert(k.to_owned(), val.to_owned());
    }
    Ok(out)
}

pub async fn run(inv: &Invocation) -> CmdResult {
    let stack = inv
        .str("stack_name")
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let resource = resource_id(inv);
    require_target(stack.as_deref(), resource.as_deref())?;
    let mut parameters = parameters(inv)?;
    let event = inv
        .str("event")
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let event_file = inv
        .str("event_file")
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut test_event_name = inv
        .str("test_event_name")
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let given = [
        event.is_some(),
        event_file.is_some(),
        test_event_name.is_some(),
    ];
    if given.iter().filter(|b| **b).count() > 1 {
        return Err(CmdError::Usage(
            "Only one of '--event-file', '--event' and '--test-event-name' can be provided. Please check that you don't have more than one specified in the command or in a configuration file".into(),
        ));
    }
    let payload_file = match event_file.as_deref() {
        Some("-") => {
            emit(Out::Info(
                "Reading event from stdin (you can also pass it from file with --event-file)"
                    .into(),
            ));
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s)?;
            Some(s)
        }
        Some(path) => match std::fs::read_to_string(path) {
            Ok(s) => Some(s),
            Err(e) => {
                return Err(common::bad_parameter(
                    inv,
                    "event_file",
                    &format!("'{path}': {}", io_reason(&e)),
                ))
            }
        },
        None => None,
    };

    // `remote invoke` reports `str(NoRegionError)` itself, when it creates its first client:
    // in the resolution (CloudFormation, SQS), else in the executor after its log line.
    let region = common::region(inv);
    if region.is_none() && !invoke::resolves_offline(stack.as_deref(), resource.as_deref()) {
        return Err(user(common::NO_REGION_BOTOCORE));
    }
    let r = match &region {
        Some(_) => remote(inv, common::NO_REGION_BOTOCORE).await?,
        // Only the offline ARN parse runs with these clients; nothing is sent.
        None => {
            Remote::from_config(&sam_deploy::sdk::load_config(None, common::profile(inv)).await)
        }
    };
    let summary = resolve(&r, stack.as_deref(), resource.as_deref()).await?;
    if region.is_none() {
        let lambda = summary.resource_type == invoke::AWS_LAMBDA_FUNCTION;
        if test_event_name.is_some() && !lambda {
            emit(Out::Info(
                "Note: remote event is only supported for AWS Lambda Function resource.".into(),
            ));
        }
        // A function's test event needs the schemas client first.
        if !(test_event_name.is_some() && lambda) {
            emit(Out::Info(invoke::executor_message(&summary)));
        }
        return Err(user(common::NO_REGION_BOTOCORE));
    }
    let mut payload = event;
    if let Some(name) = test_event_name.as_deref() {
        if summary.resource_type == invoke::AWS_LAMBDA_FUNCTION {
            emit(Out::Debug(format!("Retrieving remote event {name}")));
            let (json, metadata) = SharedTestEvents { remote: &r }
                .get_event(name, &summary)
                .await
                .map_err(|e| user(e.0))?;
            emit(Out::Debug(format!("Remote event contents: {json}")));
            payload = Some(json);
            if let Some(t) = metadata.get("invocationType").and_then(Value::as_str) {
                parameters
                    .entry("InvocationType".into())
                    .or_insert_with(|| t.to_owned());
            }
        } else {
            emit(Out::Info(
                "Note: remote event is only supported for AWS Lambda Function resource.".into(),
            ));
            test_event_name = None;
        }
    }
    let _ = test_event_name;
    let input = InvokeInput {
        payload,
        payload_file,
        tenant_id: inv.str("tenant_id").map(str::to_owned),
        durable_execution_name: inv.str("durable_execution_name").map(str::to_owned),
        parameters,
        output_json: inv.str("output") == Some("json"),
    };
    invoke::run(&r, &summary, input, &mut emit)
        .await
        .map_err(|e| user(e.0))
}

/// click's `FileError` hint (`No such file or directory`).
pub(crate) fn io_reason(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::NotFound => "No such file or directory".into(),
        std::io::ErrorKind::PermissionDenied => "Permission denied".into(),
        _ => e.to_string(),
    }
}
