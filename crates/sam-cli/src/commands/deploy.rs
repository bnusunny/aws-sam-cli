//! `sam deploy`, non-guided (`samcli/commands/deploy/command.py`) over `sam_deploy::deploy`.

use std::sync::Arc;

use serde_json::Value;

use sam_deploy::deployer::{FailureMode, OutputMode};

use super::{common, image_repos, types, user, CmdError, CmdResult};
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
    // `image_repository_validation` (shared with package, see image_repos.rs).
    let image_repository = image_repos::image_repository(inv)?;
    let image_repositories = image_repos::image_repositories(inv)?;
    image_repos::validate(
        inv,
        &template,
        image_repository.as_deref(),
        &image_repositories,
        inv.flag("resolve_image_repos"),
        &common::overrides_map(&parameter_overrides),
    )?;
    let tags = types::tags(inv.get("tags")).map_err(|m| common::bad_parameter(inv, "tags", &m))?;
    let aws = common::aws(inv).await;
    let opts = sam_deploy::DeployOptions {
        template_file: template.display().to_string(),
        stack_name,
        s3_bucket: inv.str("s3_bucket").map(str::to_owned),
        image_repository,
        image_repositories,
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
        region_flag: inv.str("region").map(str::to_owned),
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
        ..Default::default()
    };
    let package = sam_deploy::package::Clients {
        s3: aws.s3.clone(),
        ecr: Some(aws.ecr.clone()),
        docker: Some(Arc::new(super::image_push::DockerImageClient::new(
            inv.flag("no_progressbar"),
        ))),
        cloudformation: Some(aws.cfn.clone() as Arc<_>),
        signer: None,
    };
    let mut clients = sam_deploy::deploy::DeployClients::new(package, aws.cfn.clone());
    if opts.resolve_image_repos {
        clients.companion = Some(sam_deploy::companion_stack::CompanionClients {
            cloudformation: aws.cfn.clone(),
            stacks: aws.cfn.clone(),
            ecr: aws.ecr.clone(),
            s3: aws.s3.clone(),
            account: Arc::new(StsAccount {
                region: aws.region.clone(),
                profile: common::profile(inv),
            }),
        });
    }
    let console = sam_deploy::Console::live();
    sam_deploy::deploy(&opts, &clients, &console)
        .await
        .map_err(common::deploy_error)?;
    Ok(())
}

/// The companion stack's account ID: STS `GetCallerIdentity` through the session (upstream
/// `boto3.client("sts").get_caller_identity()` in `CompanionStackManager.__init__`).
struct StsAccount {
    region: String,
    profile: Option<String>,
}

impl sam_deploy::companion_stack::AccountIdSource for StsAccount {
    fn account_id(
        &self,
    ) -> sam_common::aws::s3::BoxFuture<'_, Result<String, sam_common::aws::AwsError>> {
        Box::pin(async move {
            let cfg =
                sam_deploy::sdk::load_config(Some(self.region.clone()), self.profile.clone()).await;
            match aws_sdk_sts::Client::new(&cfg)
                .get_caller_identity()
                .send()
                .await
            {
                Ok(out) => Ok(out.account().unwrap_or_default().to_owned()),
                Err(e) => {
                    use aws_sdk_sts::error::ProvideErrorMetadata;
                    tracing::debug!("GetCallerIdentity failed: {e:?}");
                    Err(match e.code() {
                        Some(code) => sam_common::aws::AwsError::Service {
                            code: code.to_owned(),
                            message: e.message().unwrap_or_default().to_owned(),
                        },
                        None => sam_common::aws::AwsError::Client(e.to_string()),
                    })
                }
            }
        })
    }
}
