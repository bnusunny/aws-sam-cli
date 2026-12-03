//! `sam package` (`samcli/commands/package/command.py`) over `sam_deploy::package`.

use std::sync::Arc;

use serde_json::Value;

use super::{common, image_repos, types, user, CmdError, CmdResult};
use crate::params::Invocation;

pub async fn run(inv: &Invocation) -> CmdResult {
    // `SigningProfilesOptionType` converts while click parses: before the command body.
    let signing_profiles = types::signing_profiles(inv.get("signing_profiles"))
        .map_err(|m| common::bad_parameter(inv, "signing_profiles", &m))?;
    let template = common::template_file(inv, true);
    let s3_bucket = inv.str("s3_bucket").map(str::to_owned);
    let resolve_s3 = inv.flag("resolve_s3");
    // `resolve_s3_callback` never sees `--s3-bucket` (click processes `--resolve-s3`
    // first), so upstream resolves the managed bucket and uses it even when both are given.
    // `--s3-bucket`'s `artifact_callback`: required when the template has zip artifacts.
    if !resolve_s3 && s3_bucket.is_none() && has_zip_artifacts(&template) {
        return Err(CmdError::Usage("Missing option '--s3-bucket'".into()));
    }
    let image_repository = image_repos::image_repository(inv)?;
    let image_repositories = image_repos::image_repositories(inv)?;
    image_repos::validate(
        inv,
        &template,
        image_repository.as_deref(),
        &image_repositories,
        inv.flag("resolve_image_repos"),
        &common::overrides_map(&Default::default()),
    )?;
    if inv.flag("resolve_image_repos") && s3_bucket.is_none() && !resolve_s3 {
        return Err(user(
            "Cannot skip both --resolve-s3 and --s3-bucket parameters. Please provide one of these arguments.",
        ));
    }
    let opts = sam_deploy::PackageOptions {
        template_file: template.display().to_string(),
        s3_bucket: if resolve_s3 { None } else { s3_bucket },
        image_repository,
        image_repositories,
        s3_prefix: inv.str("s3_prefix").map(str::to_owned),
        kms_key_id: inv.str("kms_key_id").map(str::to_owned),
        output_template_file: inv.str("output_template_file").map(str::to_owned),
        use_json: inv.flag("use_json"),
        force_upload: inv.flag("force_upload"),
        no_progressbar: inv.flag("no_progressbar"),
        metadata: types::metadata(inv.get("metadata"))
            .map_err(|m| common::bad_parameter(inv, "metadata", &m))?,
        resolve_s3,
        region: inv.str("region").map(str::to_owned),
        signing_profiles,
        language_extensions: super::language_extensions_enabled(inv),
        ..Default::default()
    };
    let aws = common::aws(inv).await;
    let clients = sam_deploy::package::Clients {
        s3: aws.s3.clone(),
        ecr: Some(aws.ecr.clone()),
        docker: Some(Arc::new(super::image_push::DockerImageClient::new(
            inv.flag("no_progressbar"),
        ))),
        cloudformation: Some(aws.cfn.clone() as Arc<_>),
        signer: Some(aws.signer.clone() as Arc<_>),
    };
    let console = sam_common::console::Console::live();
    sam_deploy::package(&opts, &clients, &console)
        .await
        .map_err(common::deploy_error)?;
    Ok(())
}

/// `get_template_artifacts_format(template) == ZIP` for any packageable function or layer.
fn has_zip_artifacts(template: &std::path::Path) -> bool {
    let Ok(text) = std::fs::read_to_string(template) else {
        return false;
    };
    let Ok(doc) = sam_template::yaml::load_template(&text, sam_template::yaml::LoadMode::Cli)
    else {
        return false;
    };
    doc.get("Resources")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .any(|(_, r)| {
            let ty = r.get("Type").and_then(Value::as_str).unwrap_or("");
            let pt = r
                .get("Properties")
                .and_then(|p| p.get("PackageType"))
                .and_then(Value::as_str)
                .unwrap_or("Zip");
            matches!(ty, "AWS::Serverless::Function" | "AWS::Lambda::Function") && pt == "Zip"
                || matches!(
                    ty,
                    "AWS::Serverless::LayerVersion" | "AWS::Lambda::LayerVersion"
                )
        })
}
