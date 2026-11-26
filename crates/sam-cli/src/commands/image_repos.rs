//! `--image-repository` / `--image-repositories` / `--resolve-image-repos` for `sam package`
//! and `sam deploy`: the click types (`ImageRepositoryType`, `ImageRepositoriesType` in
//! `samcli/cli/types.py`) and `image_repository_validation`
//! (`samcli/lib/cli_validation/image_repository_validation.py`), which runs after every
//! option is loaded and before the command body.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::Value;

use super::{common, CmdError, CmdResult};
use crate::params::Invocation;

/// `ImageRepositoryType.convert`: an ECR URI (`BadParameter` otherwise).
pub fn image_repository(inv: &Invocation) -> CmdResult<Option<String>> {
    let Some(v) = inv.str("image_repository") else {
        return Ok(None);
    };
    if !sam_deploy::paths::is_ecr_url(v) {
        return Err(common::bad_parameter(
            inv,
            "image_repository",
            &format!("Invalid Image Repository ECR URI: {v}"),
        ));
    }
    Ok(Some(v.to_owned()))
}

/// `ImageRepositoriesType.convert` per value, then `image_repositories_callback` (merged).
pub fn image_repositories(inv: &Invocation) -> CmdResult<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    let values: Vec<String> = match inv.get("image_repositories") {
        Value::Null => Vec::new(),
        Value::Array(a) => a.iter().map(sam_translator::pyrepr::str_).collect(),
        v => vec![sam_translator::pyrepr::str_(v)],
    };
    for value in values {
        // A samconfig string holds several space-separated values.
        for tok in value.split_whitespace() {
            let parts: Vec<&str> = tok.split('=').collect();
            if parts.len() != 2 {
                return Err(common::bad_parameter(
                    inv,
                    "image_repositories",
                    "--image-repositories is not a valid format, it needs to be of the form function_logical_id=ECR_URI",
                ));
            }
            if !sam_deploy::paths::is_ecr_url(parts[1]) {
                return Err(common::bad_parameter(
                    inv,
                    "image_repositories",
                    "--image-repositories needs to have valid ECR URI as value",
                ));
            }
            out.insert(parts[0].to_owned(), parts[1].to_owned());
        }
    }
    Ok(out)
}

/// `get_template_artifacts_format(...)` contains `Image`: a function whose image property
/// is set and whose `PackageType` is `Image`.
pub fn template_has_image_artifacts(template: &Path) -> bool {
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
            let props = r.get("Properties");
            let image = props
                .and_then(|p| p.get("PackageType"))
                .and_then(Value::as_str)
                == Some("Image");
            let set = |v: Option<&Value>| v.is_some_and(|v| !matches!(v, Value::Null) && v != "");
            match ty {
                "AWS::Serverless::Function" => {
                    image
                        && (set(props.and_then(|p| p.get("ImageUri")))
                            || set(props.and_then(|p| p.get("CodeUri"))))
                }
                "AWS::Lambda::Function" => {
                    image
                        && (set(props
                            .and_then(|p| p.get("Code"))
                            .and_then(|c| c.get("ImageUri")))
                            || set(props.and_then(|p| p.get("Code"))))
                }
                _ => false,
            }
        })
}

/// Full paths of the template's Image functions (`SamFunctionProvider`, every stack).
pub fn image_function_full_paths(
    template: &Path,
    overrides: &serde_json::Map<String, Value>,
) -> BTreeSet<String> {
    let Ok((stacks, _)) = sam_local::providers::get_stacks(
        template,
        &sam_local::providers::StackOptions {
            parameter_overrides: overrides.clone(),
            global_parameter_overrides: Default::default(),
        },
    ) else {
        return BTreeSet::new();
    };
    let Ok(provider) = sam_local::providers::FunctionProvider::new(stacks) else {
        return BTreeSet::new();
    };
    provider
        .functions
        .iter()
        .filter(|f| f.packagetype == sam_local::providers::IMAGE)
        .map(|f| f.full_path())
        .collect()
}

/// `image_repository_validation(support_resolve_image_repos=True)`.
pub fn validate(
    inv: &Invocation,
    template: &Path,
    image_repository: Option<&str>,
    image_repositories: &BTreeMap<String, String>,
    resolve_image_repos: bool,
    overrides: &serde_json::Map<String, Value>,
) -> CmdResult {
    let guided = inv.flag("guided");
    let required = template_has_image_artifacts(template);
    let available = "'--image-repositories', '--image-repository', '--resolve-image-repos'";
    let usage = |m: String| CmdError::Usage(m);
    let count = usize::from(image_repository.is_some())
        + usize::from(!image_repositories.is_empty())
        + usize::from(resolve_image_repos);
    if count > 1 {
        return Err(usage(format!(
            "Only one of the following can be provided: {available}. Do you have multiple specified in the command or in a configuration file?"
        )));
    }
    if !guided && count == 0 && required {
        return Err(usage(format!("Missing option {available}")));
    }
    if !guided && !image_repositories.is_empty() && !resolve_image_repos {
        let functions = image_function_full_paths(template, overrides);
        // `get_resource_full_path_by_id`: a given id names a function by full path or
        // logical id (root stack); an unknown id maps to `None`.
        let given: BTreeSet<Option<String>> = image_repositories
            .keys()
            .map(|k| {
                functions
                    .iter()
                    .find(|f| *f == k || f.rsplit('/').next() == Some(k.as_str()))
                    .cloned()
            })
            .collect();
        let functions: BTreeSet<Option<String>> = functions.into_iter().map(Some).collect();
        if functions != given {
            return Err(usage(
                "Incomplete list of function logical ids specified for '--image-repositories'.You can also add --resolve-image-repos to automatically create missing repositories.".into(),
            ));
        }
    }
    Ok(())
}
