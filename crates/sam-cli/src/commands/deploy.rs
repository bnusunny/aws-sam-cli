//! `sam deploy`, non-guided (`samcli/commands/deploy/command.py`) over `sam_deploy::deploy`.

use std::sync::Arc;

use serde_json::Value;

use sam_deploy::deployer::{FailureMode, OutputMode};

use super::{common, types, user, CmdError, CmdResult};
use crate::params::Invocation;

pub async fn run(inv: &Invocation) -> CmdResult {
    let guided = inv.flag("guided");
    let output = match inv.str("output") {
        Some("json") => OutputMode::Json,
        _ => OutputMode::Text,
    };
    // `guided_deploy_stack_name` runs as a click callback, before the command body.
    let stack_name = match inv.str("stack_name").filter(|s| !s.is_empty()) {
        Some(s) => s.to_owned(),
        None if !guided => {
            return Err(CmdError::Usage(
                "Missing option '--stack-name', 'sam deploy --guided' can be used to provide and save needed parameters for future deploys."
                    .into(),
            ))
        }
        None => "sam-app".into(),
    };
    if guided && output == OutputMode::Json {
        return Err(CmdError::Usage(
            "--guided is not compatible with --output json".into(),
        ));
    }
    if guided {
        // shortcut: the guided prompts and samconfig write (GuidedContext) are not ported.
        return Err(CmdError::Sam(sam_common::Error::NotImplemented(
            "sam deploy --guided".into(),
        )));
    }
    if !matches!(inv.get("signing_profiles"), Value::Null)
        && inv.get("signing_profiles") != &Value::Object(Default::default())
    {
        return Err(user(
            "--signing-profiles is not supported by sam-rs yet (no AWS Signer client)",
        ));
    }
    let template = common::template_file(inv, true);
    let parameter_overrides = common::parameter_overrides(inv)?;
    let tags = types::tags(inv.get("tags")).map_err(|m| common::bad_parameter(inv, "tags", &m))?;
    let aws = common::aws(inv).await;
    let opts = sam_deploy::DeployOptions {
        template_file: template.display().to_string(),
        stack_name,
        s3_bucket: inv.str("s3_bucket").map(str::to_owned),
        image_repository: inv.str("image_repository").map(str::to_owned),
        image_repositories: types::image_repositories(inv.get("image_repositories"))
            .map_err(|m| common::bad_parameter(inv, "image_repositories", &m))?,
        force_upload: inv.flag("force_upload"),
        no_progressbar: inv.flag("no_progressbar"),
        s3_prefix: inv.str("s3_prefix").map(str::to_owned),
        kms_key_id: inv.str("kms_key_id").map(str::to_owned),
        parameter_overrides,
        capabilities: types::string_list(inv.get("capabilities")),
        no_execute_changeset: inv.flag("no_execute_changeset"),
        role_arn: inv.str("role_arn").map(str::to_owned),
        notification_arns: types::string_list(inv.get("notification_arns")),
        fail_on_empty_changeset: inv.flag("fail_on_empty_changeset"),
        use_json: inv.flag("use_json"),
        tags,
        metadata: types::metadata(inv.get("metadata"))
            .map_err(|m| common::bad_parameter(inv, "metadata", &m))?,
        guided,
        confirm_changeset: inv.flag("confirm_changeset"),
        region: Some(aws.region.clone()),
        resolve_s3: inv.flag("resolve_s3"),
        resolve_image_repos: inv.flag("resolve_image_repos"),
        disable_rollback: inv.flag("disable_rollback"),
        on_failure: inv
            .str("on_failure")
            .and_then(FailureMode::parse)
            .unwrap_or_default(),
        max_wait_duration: inv
            .get("max_wait_duration")
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(60),
        express: inv.flag("express"),
        output,
        language_extensions: super::language_extensions_enabled(inv),
        ..Default::default()
    };
    let package = sam_deploy::package::Clients {
        s3: aws.s3.clone(),
        ecr: Some(aws.ecr.clone()),
        docker: None,
        cloudformation: Some(aws.cfn.clone() as Arc<_>),
        signer: None,
    };
    let clients = sam_deploy::deploy::DeployClients::new(package, aws.cfn.clone());
    let console = sam_deploy::Console::live();
    sam_deploy::deploy(&opts, &clients, &console)
        .await
        .map_err(common::deploy_error)?;
    Ok(())
}
