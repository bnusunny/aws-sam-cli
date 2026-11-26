//! Pieces every ported command shares: the template option callback, the boto session
//! region, AWS clients, and click's `BadParameter` text.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;

use super::{CmdError, CmdResult};
use crate::params::Invocation;

/// `SAM_TEMPLATE_FILE_NAMES`.
const TEMPLATE_NAMES: &[&str] = &["template.yaml", "template.yml", "template.json"];
/// `DEFAULT_BUILT_TEMPLATE_PATH`.
pub const BUILT_TEMPLATE: &str = ".aws-sam/build/template.yaml";
/// The option's literal default (`_TEMPLATE_OPTION_DEFAULT_VALUE`).
const TEMPLATE_DEFAULT: &str = "template.[yaml|yml|json]";

/// The process working directory.
pub fn cwd() -> PathBuf {
    std::env::current_dir().unwrap_or_default()
}

/// `os.path.abspath`: absolute and lexically normalised (no symlink resolution).
pub fn abspath(p: &Path) -> PathBuf {
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd().join(p)
    };
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// `get_or_default_template_file_name`: the given template, or the first existing default
/// (`.aws-sam/build/template.yaml` first when `include_build`), else `template.yml`.
pub fn template_file(inv: &Invocation, include_build: bool) -> PathBuf {
    let given = inv.str("template_file").unwrap_or(TEMPLATE_DEFAULT);
    if given != TEMPLATE_DEFAULT {
        return abspath(Path::new(given));
    }
    let mut search: Vec<&str> = Vec::new();
    if include_build {
        search.push(BUILT_TEMPLATE);
    }
    search.extend(TEMPLATE_NAMES);
    let found = search
        .into_iter()
        .find(|p| Path::new(p).exists())
        .unwrap_or("template.yml");
    abspath(Path::new(found))
}

/// The environment as a map (what boto would see).
pub fn env_map() -> BTreeMap<String, String> {
    std::env::vars().collect()
}

/// `--region`, else the boto session region (`AWS_DEFAULT_REGION`, then the profile's).
pub fn region(inv: &Invocation) -> Option<String> {
    sam_local::env_vars::session_region(inv.str("region"), profile(inv).as_deref(), &env_map())
}

/// `command_exception_handler`'s `RegionError` for botocore's `NoRegionError`.
pub const NO_REGION: &str =
    "No region information found. Please provide --region parameter or configure default region settings.";
/// `str(NoRegionError())`, where a command's own handler words it.
pub const NO_REGION_BOTOCORE: &str = "You must specify a region.";

/// The region a regional client needs; without one botocore raises `NoRegionError`,
/// which the command reports as `msg` (exit 1). No us-east-1 fallback.
pub fn require_region(inv: &Invocation, msg: &str) -> CmdResult<String> {
    region(inv).ok_or_else(|| super::user(msg))
}

pub fn profile(inv: &Invocation) -> Option<String> {
    inv.str("profile").map(str::to_owned)
}

/// click `BadParameter` raised for option `name` (`Invalid value for '--x': msg`).
pub fn bad_parameter(inv: &Invocation, name: &str, msg: &str) -> CmdError {
    let hint = inv
        .spec
        .option(name)
        .map(|o| o.error_hint())
        .unwrap_or_else(|| format!("'--{}'", name.replace('_', "-")));
    CmdError::Usage(format!("Invalid value for {hint}: {msg}"))
}

/// `--parameter-overrides`, converted (exit 2 on a bad value, as click).
pub fn parameter_overrides(inv: &Invocation) -> CmdResult<indexmap::IndexMap<String, String>> {
    super::types::parameter_overrides(inv.get("parameter_overrides"))
        .map_err(|m| bad_parameter(inv, "parameter_overrides", &m))
}

/// The overrides as the JSON map the template libraries take.
pub fn overrides_map(o: &indexmap::IndexMap<String, String>) -> serde_json::Map<String, Value> {
    o.iter()
        .map(|(k, v)| (k.clone(), Value::String(v.clone())))
        .collect()
}

/// The AWS clients `package`, `deploy` and `delete` use, built from the default chain
/// (`--region`, `--profile`; `AWS_ENDPOINT_URL` is honoured by aws-config).
pub struct Aws {
    pub region: String,
    pub s3: Arc<sam_deploy::sdk::SdkS3>,
    pub cfn: Arc<sam_deploy::sdk::SdkCloudFormation>,
    pub ecr: Arc<sam_deploy::sdk::SdkEcr>,
    pub signer: Arc<sam_deploy::sdk::SdkSigner>,
}

pub async fn aws(inv: &Invocation) -> Aws {
    let region = region(inv).unwrap_or_else(|| "us-east-1".into());
    aws_in(region, profile(inv)).await
}

/// [`aws`] for a region chosen at run time (the `--guided` answer).
pub async fn aws_in(region: String, profile: Option<String>) -> Aws {
    let cfg = sam_deploy::sdk::load_config(Some(region.clone()), profile).await;
    Aws {
        region,
        s3: Arc::new(sam_deploy::sdk::SdkS3::from_config(&cfg)),
        cfn: Arc::new(sam_deploy::sdk::SdkCloudFormation::from_config(&cfg)),
        ecr: Arc::new(sam_deploy::sdk::SdkEcr::from_config(&cfg)),
        signer: Arc::new(sam_deploy::sdk::SdkSigner::from_config(&cfg)),
    }
}

/// A `sam_deploy::DeployError` at the command boundary: usage errors print with the usage
/// frame (exit 2), the rest as `Error: <msg>` (exit 1).
pub fn deploy_error(e: sam_deploy::DeployError) -> CmdError {
    if matches!(e, sam_deploy::DeployError::Aborted) {
        eprintln!("Aborted!");
        return CmdError::Exit(1);
    }
    if e.exit_code() == 2 {
        CmdError::Usage(e.to_string())
    } else {
        super::user(e.to_string())
    }
}
