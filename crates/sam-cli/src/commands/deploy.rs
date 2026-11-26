//! `sam deploy` (`samcli/commands/deploy/command.py`) over `sam_deploy::deploy`; `--guided`
//! runs the prompts of [`guided`] first.

mod guided;

use std::sync::Arc;

use serde_json::Value;

use sam_deploy::deployer::{FailureMode, OutputMode};

use super::{common, image_repos, types, CmdError, CmdResult};
use crate::params::Invocation;

pub async fn run(inv: &Invocation) -> CmdResult {
    // `SigningProfilesOptionType` converts while click parses: before the command body.
    let signing_profiles = types::signing_profiles(inv.get("signing_profiles"))
        .map_err(|m| common::bad_parameter(inv, "signing_profiles", &m))?;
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
    let guided_ctx = if guided {
        Some(guided::run(inv, &template, &signing_profiles, &image_repositories).await?)
    } else {
        None
    };
    let tags = types::tags(inv.get("tags")).map_err(|m| common::bad_parameter(inv, "tags", &m))?;
    let aws = match &guided_ctx {
        Some(_) => None,
        None => Some(common::aws(inv).await),
    };
    let aws = match (&guided_ctx, &aws) {
        (Some(g), _) => &g.aws,
        (None, Some(a)) => a,
        (None, None) => unreachable!("clients are built for a non-guided deploy"),
    };
    let mut opts = sam_deploy::DeployOptions {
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
        guided: false,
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
        signing_profiles,
        output,
        language_extensions: super::language_extensions_enabled(inv),
        ..Default::default()
    };
    if let Some(g) = &guided_ctx {
        // The guided answers replace the options (`guided_context.guided_*` in do_cli).
        opts.stack_name = g.stack_name.clone();
        opts.s3_bucket = Some(g.s3_bucket.clone());
        opts.s3_prefix = Some(g.s3_prefix.clone());
        opts.region = Some(g.region.clone());
        opts.capabilities = Some(g.capabilities.clone());
        opts.parameter_overrides = g.parameter_overrides.clone();
        opts.confirm_changeset = g.confirm_changeset;
        opts.disable_rollback = g.disable_rollback;
        opts.resolve_s3 = false;
        opts.signing_profiles = g.signing_profiles.clone().unwrap_or_default();
        opts.signing_profiles_none = g.signing_declined;
        opts.image_repositories = g.image_repositories.clone();
        opts.resolve_image_repos = false;
        opts.image_repository = None;
    }
    let package = sam_deploy::package::Clients {
        s3: aws.s3.clone(),
        ecr: Some(aws.ecr.clone()),
        docker: Some(Arc::new(super::image_push::DockerImageClient::new(
            inv.flag("no_progressbar"),
        ))),
        cloudformation: Some(aws.cfn.clone() as Arc<_>),
        signer: Some(aws.signer.clone() as Arc<_>),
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

/// Functions and layers that need a signing profile in `sam deploy --guided`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CodeSignTargets {
    /// Logical ids of functions with a `CodeSigningConfigArn` (a set upstream; sorted here).
    pub functions: std::collections::BTreeSet<String>,
    /// Layer name (the logical id of a template layer, `<name>-<version>-<sha256[:10]>` of
    /// an ARN) -> the functions with a code signing config that use it, in first-seen order.
    pub layers: indexmap::IndexMap<String, std::collections::BTreeSet<String>>,
}

/// `signer_config_per_function(stacks)` (`samcli/commands/deploy/code_signer_utils.py`):
/// over `SamFunctionProvider(stacks).get_all()`, every function whose
/// `CodeSigningConfigArn` is truthy, and the layers those functions reference.
pub fn signer_config_per_function(
    stacks: Vec<sam_local::providers::Stack>,
) -> Result<CodeSignTargets, sam_local::LocalError> {
    let provider = sam_local::providers::FunctionProvider::new(stacks)?;
    let mut out = CodeSignTargets::default();
    for f in provider.get_all() {
        let truthy = match &f.codesign_config_arn {
            None | Some(Value::Null) | Some(Value::Bool(false)) => false,
            Some(Value::String(s)) => !s.is_empty(),
            Some(Value::Object(m)) => !m.is_empty(),
            Some(Value::Array(a)) => !a.is_empty(),
            Some(_) => true,
        };
        if !truthy {
            continue;
        }
        out.functions.insert(f.name.clone());
        for layer in &f.layers {
            out.layers
                .entry(layer_name(layer))
                .or_default()
                .insert(f.name.clone());
        }
    }
    Ok(out)
}

/// `LayerVersion.name` (`_compute_layer_name`).
fn layer_name(layer: &sam_local::providers::LayerVersion) -> String {
    use sha2::Digest;
    if layer.is_defined_within_template() {
        return layer.arn.clone();
    }
    let mut parts = layer.arn.rsplitn(3, ':');
    let (version, name) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let digest = hex::encode(sha2::Sha256::digest(layer.arn.as_bytes()));
    format!("{name}-{version}-{}", &digest[..10])
}

/// The companion stack's account ID: STS `GetCallerIdentity` through the session (upstream
/// `boto3.client("sts").get_caller_identity()` in `CompanionStackManager.__init__`).
pub(super) struct StsAccount {
    pub(super) region: String,
    pub(super) profile: Option<String>,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signer_config_lists_signed_functions_and_their_layers() {
        let template = serde_json::json!({
            "Resources": {
                "Signed": {"Type": "AWS::Serverless::Function", "Properties": {
                    "CodeUri": "a/", "Handler": "h", "Runtime": "python3.12",
                    "CodeSigningConfigArn": "arn:csc",
                    "Layers": [{"Ref": "Shared"}, "arn:aws:lambda:us-east-1:123456789012:layer:ext:3"]}},
                "Plain": {"Type": "AWS::Serverless::Function", "Properties": {
                    "CodeUri": "b/", "Handler": "h", "Runtime": "python3.12",
                    "Layers": [{"Ref": "Shared"}]}},
                "Shared": {"Type": "AWS::Serverless::LayerVersion", "Properties": {"ContentUri": "l/"}}
            }
        });
        let stack = sam_local::providers::Stack {
            parent_stack_path: String::new(),
            name: String::new(),
            location: "template.yaml".into(),
            parameters: Default::default(),
            template,
            original_template: None,
            metadata: Default::default(),
        };
        let t = signer_config_per_function(vec![stack]).unwrap();
        assert_eq!(t.functions.iter().collect::<Vec<_>>(), vec!["Signed"]);
        let layers: Vec<&String> = t.layers.keys().collect();
        assert_eq!(layers[0], "Shared");
        assert!(layers[1].starts_with("ext-3-"), "{layers:?}");
        assert_eq!(layers[1].len(), "ext-3-".len() + 10);
        assert_eq!(
            t.layers["Shared"].iter().collect::<Vec<_>>(),
            vec!["Signed"]
        );
    }
}
