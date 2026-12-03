//! `sam publish` (`samcli/commands/publish/command.py`) over `sam_deploy::publish`.

use serde_json::Value;

use sam_deploy::publish::{self, PublishError, CREATE_APPLICATION};

use super::{common, user, CmdResult};
use crate::params::Invocation;

const SAM_PUBLISH_DOC: &str = "https://docs.aws.amazon.com/serverless-application-model/latest/developerguide/serverless-sam-template-publishing-applications.html";
const SAM_PACKAGE_DOC: &str = "https://docs.aws.amazon.com/serverless-application-model/latest/developerguide/sam-cli-command-reference-sam-package.html";
const CONSOLE_URL: &str = "https://console.aws.amazon.com/serverlessrepo/home?region=";

pub async fn run(inv: &Invocation) -> CmdResult {
    let console = sam_common::console::Console::live();
    let path = common::template_file(inv, true);
    let mut template = match read_template(&path) {
        Ok(t) => t,
        Err(m) => {
            console.echo("Publish Failed");
            return Err(user(m));
        }
    };
    if let Some(v) = inv.str("semantic_version").filter(|v| !v.is_empty()) {
        publish::override_semantic_version(&mut template, v);
    }
    // `boto3.client("serverlessrepo")` without a region: `NoRegionError`, which
    // `command_exception_handler` words as a `RegionError` (no "Publish Failed").
    let region = Some(common::require_region(inv, common::NO_REGION)?);
    let cfg = sam_deploy::sdk::load_config(region.clone(), common::profile(inv)).await;
    let client = publish::client(&cfg);
    let out = match publish::publish_application(
        &client,
        &template,
        inv.flag("fail_on_same_version"),
        &console,
    )
    .await
    {
        Ok(o) => o,
        // Not a `ServerlessRepoError`: no "Publish Failed", `SDKError(str(ex))`.
        Err(PublishError::ParamValidation(m)) => return Err(user(m)),
        Err(e) => {
            console.echo("Publish Failed");
            return Err(user(match e {
                PublishError::InvalidS3Uri(_) => format!(
                    "Your SAM template contains invalid S3 URIs. Please make sure that you have uploaded application artifacts to S3 by packaging the template. See more details in {SAM_PACKAGE_DOC}"
                ),
                PublishError::Repo(m) | PublishError::ParamValidation(m) => {
                    format!("{m}\nPlease follow the instructions in {SAM_PUBLISH_DOC}")
                }
            }));
        }
    };
    console.echo("Publish Succeeded");
    let details = python_json_indent2(&Value::Object(out.details));
    if out.actions.contains(&CREATE_APPLICATION) {
        console.echo(&format!(
            "Created new application with the following metadata:\n{details}"
        ));
    } else {
        console.echo(&format!(
            "The following metadata of application \"{}\" has been updated:\n{details}",
            out.application_id
        ));
    }
    console.echo(&format!(
        "Click the link below to view your application in AWS console:\n{CONSOLE_URL}{}#/published-applications/{}",
        region.as_deref().unwrap_or("None"),
        out.application_id.replace('/', "~")
    ));
    Ok(())
}

/// `get_template_data`.
fn read_template(path: &std::path::Path) -> Result<Value, String> {
    if !path.exists() {
        return Err(format!("Template file not found at {}", path.display()));
    }
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("Failed to parse template: {e}"))?;
    sam_template::yaml::load_template(&text, sam_template::yaml::LoadMode::Cli)
        .map_err(|e| format!("Failed to parse template: {e}"))
}

/// `json.dumps(v, indent=2)` (ASCII-escaped, as `ensure_ascii=True`).
fn python_json_indent2(v: &Value) -> String {
    let s = serde_json::to_string_pretty(v).unwrap_or_default();
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            let mut buf = [0u16; 2];
            for u in c.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{u:04x}"));
            }
        }
    }
    out
}
