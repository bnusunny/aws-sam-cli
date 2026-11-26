//! `sam deploy` without `--guided` (`samcli/commands/deploy/command.py::do_cli`,
//! `samcli/commands/deploy/deploy_context.py`, `samcli/commands/deploy/utils.py`):
//! package to a temporary template, then create, show, execute and follow a change set.

use std::collections::BTreeMap;
use std::sync::Arc;

use indexmap::IndexMap;
use serde_json::{json, Map, Value};

use sam_common::aws::cloudformation::{DeploymentConfig, Parameter, Tag};
use sam_template::pyjson;

use crate::bootstrap;
use crate::console::Console;
use crate::deployer::{Clock, Deployer, FailureMode, OutputMode, SystemClock};
use crate::error::{DeployError, Result};
use crate::package::{self, Clients, PackageOptions};
use crate::uploaders::{S3Uploader, SigningProfiles};

/// `sam deploy` options (upstream flag in parentheses).
#[derive(Debug, Clone)]
pub struct DeployOptions {
    pub template_file: String,
    pub stack_name: String,
    pub s3_bucket: Option<String>,
    pub image_repository: Option<String>,
    pub image_repositories: BTreeMap<String, String>,
    pub force_upload: bool,
    pub no_progressbar: bool,
    pub s3_prefix: Option<String>,
    pub kms_key_id: Option<String>,
    /// `--parameter-overrides`, in the order given.
    pub parameter_overrides: IndexMap<String, String>,
    /// `--capabilities`; `None` sends no `Capabilities`.
    pub capabilities: Option<Vec<String>>,
    /// `--no-execute-changeset`.
    pub no_execute_changeset: bool,
    pub role_arn: Option<String>,
    pub notification_arns: Option<Vec<String>>,
    /// `--fail-on-empty-changeset` (default true).
    pub fail_on_empty_changeset: bool,
    pub use_json: bool,
    /// `--tags`, in the order given.
    pub tags: IndexMap<String, String>,
    pub metadata: Option<BTreeMap<String, String>>,
    pub guided: bool,
    pub confirm_changeset: bool,
    /// The region the clients were built for (printed; `--region`).
    pub region: Option<String>,
    pub signing_profiles: SigningProfiles,
    /// `signing_profiles` is `None` upstream (code signing declined at the `--guided`
    /// prompt): printed `null`.
    pub signing_profiles_none: bool,
    /// `--region` as given (`ctx.region`). Upstream prints the S3 client's region only when
    /// there is a bucket (`DeployContext.run`); otherwise this, `None` when not given.
    pub region_flag: Option<String>,
    pub resolve_s3: bool,
    pub resolve_image_repos: bool,
    pub disable_rollback: bool,
    /// `--on-failure` (default `ROLLBACK`).
    pub on_failure: FailureMode,
    /// `--max-wait-duration` minutes (default 60).
    pub max_wait_duration: u32,
    pub express: bool,
    pub output: OutputMode,
    /// `SAM_CLI_POLL_DELAY`; `None` reads the environment (default 5 s).
    pub poll_delay: Option<f64>,
    pub cwd: Option<String>,
    /// `--language-extensions`, already combined with `SAM_CLI_ENABLE_LANGUAGE_EXTENSIONS`;
    /// passed to the package step.
    pub language_extensions: bool,
}

impl Default for DeployOptions {
    fn default() -> Self {
        DeployOptions {
            template_file: "template.yaml".into(),
            stack_name: String::new(),
            s3_bucket: None,
            image_repository: None,
            image_repositories: BTreeMap::new(),
            force_upload: false,
            no_progressbar: false,
            s3_prefix: None,
            kms_key_id: None,
            parameter_overrides: IndexMap::new(),
            language_extensions: false,
            capabilities: None,
            no_execute_changeset: false,
            role_arn: None,
            notification_arns: None,
            fail_on_empty_changeset: true,
            use_json: false,
            tags: IndexMap::new(),
            metadata: None,
            guided: false,
            confirm_changeset: false,
            region: None,
            signing_profiles: SigningProfiles::new(),
            signing_profiles_none: false,
            region_flag: None,
            resolve_s3: false,
            resolve_image_repos: false,
            disable_rollback: false,
            on_failure: FailureMode::Rollback,
            max_wait_duration: 60,
            express: false,
            output: OutputMode::Text,
            poll_delay: None,
            cwd: None,
        }
    }
}

/// How a deploy ended (when it did not fail).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeployOutcome {
    /// Executed and reached `*_COMPLETE`.
    Deployed { changeset_id: String },
    /// `--no-execute-changeset`.
    ChangesetCreated { changeset_id: String },
    /// `--confirm-changeset` answered no.
    Declined { changeset_id: String },
    /// Empty change set with `--no-fail-on-empty-changeset`.
    NoChanges,
}

const MAX_TEMPLATE_SIZE: usize = 51200;

/// `merge_parameters(template_dict, parameter_overrides)`.
pub fn merge_parameters(
    template: &Map<String, Value>,
    overrides: &IndexMap<String, String>,
) -> Vec<Parameter> {
    let Some(Value::Object(params)) = template.get("Parameters") else {
        return Vec::new();
    };
    params
        .keys()
        .map(|k| match overrides.get(k) {
            Some(v) => Parameter {
                parameter_key: k.clone(),
                parameter_value: Some(v.clone()),
                use_previous_value: None,
            },
            None => Parameter {
                parameter_key: k.clone(),
                parameter_value: None,
                use_previous_value: Some(true),
            },
        })
        .collect()
}

/// `hide_noecho_parameter_overrides`.
pub fn hide_noecho_parameter_overrides(
    template: &Map<String, Value>,
    overrides: &IndexMap<String, String>,
) -> IndexMap<String, String> {
    let params = template.get("Parameters").and_then(Value::as_object);
    overrides
        .iter()
        .map(|(k, v)| {
            let hidden = params
                .and_then(|p| p.get(k))
                .and_then(Value::as_object)
                .and_then(|p| p.get("NoEcho"))
                .is_some_and(crate::exporter::truthy);
            (
                k.clone(),
                if hidden {
                    "*****".to_string()
                } else {
                    v.clone()
                },
            )
        })
        .collect()
}

/// `json.dumps(v)`: `", "` / `": "` separators, `ensure_ascii=True`.
pub(crate) fn py_json(v: &Value) -> String {
    pyjson::dumps(v, &pyjson::DumpOptions::default())
}

/// `print_deploy_args`.
#[allow(clippy::too_many_arguments)]
pub fn print_deploy_args(
    console: &Console,
    stack_name: &str,
    s3_bucket: Option<&str>,
    image_repository: Option<Value>,
    region: Option<&str>,
    capabilities: Option<&[String]>,
    parameter_overrides: &IndexMap<String, String>,
    confirm_changeset: bool,
    signing_profiles: Option<&SigningProfiles>,
    disable_rollback: bool,
) {
    let py_bool = |b: bool| if b { "True" } else { "False" };
    let caps = py_json(&capabilities.map(|c| json!(c)).unwrap_or(Value::Null));
    let params: Map<String, Value> = parameter_overrides
        .iter()
        .map(|(k, v)| (k.clone(), Value::String(v.clone())))
        .collect();
    let signing: Option<Map<String, Value>> = signing_profiles.map(|profiles| {
        profiles
            .iter()
            .map(|(k, p)| {
                (
                    k.clone(),
                    json!({"profile_name": p.profile_name, "profile_owner": p.profile_owner.as_deref().unwrap_or("")}),
                )
            })
            .collect()
    });
    console.echo("\n\tDeploying with following values\n\t===============================");
    console.echo(&format!("\tStack name                   : {stack_name}"));
    console.echo(&format!(
        "\tRegion                       : {}",
        region.unwrap_or("None")
    ));
    console.echo(&format!(
        "\tConfirm changeset            : {}",
        py_bool(confirm_changeset)
    ));
    console.echo(&format!(
        "\tDisable rollback             : {}",
        py_bool(disable_rollback)
    ));
    if let Some(repo) = image_repository.filter(crate::exporter::truthy) {
        let msg = "Deployment image repository  : ";
        let prefix = " ".repeat(msg.len() + 8);
        console.echo(&format!("\t{msg}"));
        let text = match &repo {
            Value::Object(_) => pyjson::dumps(&repo, &pyjson::DumpOptions::indented(4)),
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let indented: Vec<String> = text
            .split_inclusive('\n')
            .map(|l| {
                if l.trim().is_empty() {
                    l.to_string()
                } else {
                    format!("{prefix}{l}")
                }
            })
            .collect();
        console.echo(&indented.concat());
    }
    console.echo(&format!(
        "\tDeployment s3 bucket         : {}",
        s3_bucket.unwrap_or("None")
    ));
    console.echo(&format!("\tCapabilities                 : {caps}"));
    console.echo(&format!(
        "\tParameter overrides          : {}",
        py_json(&Value::Object(params))
    ));
    console.echo(&format!(
        "\tSigning Profiles             : {}",
        py_json(&signing.map(Value::Object).unwrap_or(Value::Null))
    ));
    console.echo("\nInitiating deployment\n=====================\n");
}

/// `auth_per_resource` over the packaged template's functions: `(name, has_auth)` for
/// every Api/HttpApi event and Function URL. shortcut: looks at the template's own
/// `AWS::Serverless::Function` resources (no `Globals`, nested stacks or OpenAPI files);
/// upgrade when the stack provider lands in sam-common.
pub fn auth_per_resource(template: &Map<String, Value>) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let Some(resources) = template.get("Resources").and_then(Value::as_object) else {
        return out;
    };
    for (name, r) in resources {
        if r.get("Type").and_then(Value::as_str) != Some("AWS::Serverless::Function") {
            continue;
        }
        let props = r.get("Properties").and_then(Value::as_object);
        if let Some(events) = props
            .and_then(|p| p.get("Events"))
            .and_then(Value::as_object)
        {
            for ev in events.values() {
                for (ty, id) in [("Api", "RestApiId"), ("HttpApi", "ApiId")] {
                    if ev.get("Type").and_then(Value::as_str) != Some(ty) {
                        continue;
                    }
                    let ep = ev.get("Properties");
                    let has = ep
                        .and_then(|p| p.get("Auth"))
                        .is_some_and(crate::exporter::truthy)
                        || ep
                            .and_then(|p| p.get(id))
                            .is_some_and(|api| api_has_auth(resources, api));
                    out.push((name.clone(), has));
                }
            }
        }
        if let Some(url) = props
            .and_then(|p| p.get("FunctionUrlConfig"))
            .and_then(Value::as_object)
        {
            let auth = url.get("AuthType").and_then(Value::as_str);
            out.push((format!("{name} Function Url"), auth != Some("NONE")));
        }
    }
    out
}

fn api_has_auth(resources: &Map<String, Value>, api: &Value) -> bool {
    let name = match api {
        Value::String(s) => s.as_str(),
        Value::Object(m) => m.get("Ref").and_then(Value::as_str).unwrap_or(""),
        _ => "",
    };
    let Some(r) = resources.get(name) else {
        return false;
    };
    let ty = r.get("Type").and_then(Value::as_str).unwrap_or("");
    if ty == "AWS::ApiGateway::RestApi" || ty == "AWS::ApiGatewayV2::Api" {
        return true;
    }
    let props = r.get("Properties");
    if props
        .and_then(|p| p.get("Auth"))
        .is_some_and(crate::exporter::truthy)
    {
        return true;
    }
    let body = props
        .and_then(|p| p.get("DefinitionBody"))
        .and_then(Value::as_object);
    body.is_some_and(|b| {
        b.get("security").is_some_and(crate::exporter::truthy)
            || b.get("paths")
                .and_then(Value::as_object)
                .is_some_and(|paths| {
                    paths.values().filter_map(Value::as_object).any(|verbs| {
                        verbs
                            .values()
                            .filter_map(Value::as_object)
                            .any(|op| op.get("security").is_some_and(crate::exporter::truthy))
                    })
                })
    })
}

/// What `deploy` needs: the package clients plus CloudFormation, and a clock.
#[derive(Clone)]
pub struct DeployClients {
    pub package: Clients,
    pub cloudformation: Arc<dyn sam_common::aws::cloudformation::CloudFormationApi>,
    pub clock: Arc<dyn Clock>,
    /// `--resolve-image-repos` (the ECR companion stack); required only with that flag.
    pub companion: Option<crate::companion_stack::CompanionClients>,
}

impl DeployClients {
    pub fn new(
        package: Clients,
        cloudformation: Arc<dyn sam_common::aws::cloudformation::CloudFormationApi>,
    ) -> Self {
        DeployClients {
            package,
            cloudformation,
            clock: Arc::new(SystemClock),
            companion: None,
        }
    }
}

/// `sam deploy` (non-guided).
pub async fn deploy(
    opts: &DeployOptions,
    clients: &DeployClients,
    console: &Console,
) -> Result<DeployOutcome> {
    let json_mode = opts.output == OutputMode::Json;
    if opts.guided {
        return Err(DeployError::Usage(
            "--guided is not supported by this library API; resolve the prompts first".into(),
        ));
    }
    if opts.confirm_changeset && json_mode {
        return Err(DeployError::Usage(
            "--confirm-changeset is not compatible with --output json".into(),
        ));
    }
    let mut s3_bucket = opts.s3_bucket.clone();
    if opts.resolve_s3 {
        if s3_bucket.as_deref().is_some_and(|b| !b.is_empty()) {
            return Err(DeployError::DeployResolveS3AndS3Set);
        }
        if json_mode {
            let quiet = Console::capture([]);
            let b = bootstrap::manage_stack(clients.cloudformation.as_ref(), &quiet).await?;
            console.echo(&py_json(&json!({"type": "info", "managed_s3_bucket": b})));
            s3_bucket = Some(b);
        } else {
            let b = bootstrap::manage_stack(clients.cloudformation.as_ref(), console).await?;
            bootstrap::print_managed_s3_bucket_info(&b, console);
            s3_bucket = Some(b);
        }
    }
    let mut image_repositories = opts.image_repositories.clone();
    if opts.resolve_image_repos {
        let companion = clients.companion.as_ref().ok_or_else(|| {
            DeployError::Usage("--resolve-image-repos needs the companion stack clients".into())
        })?;
        image_repositories = crate::companion_stack::sync_ecr_stack(
            &opts.template_file,
            &opts.stack_name,
            opts.region.as_deref().unwrap_or("us-east-1"),
            s3_bucket.clone(),
            opts.s3_prefix.clone(),
            &image_repositories,
            companion,
            console,
        )
        .await?;
    }

    // Package into a temporary template.
    let tmp = tempfile::NamedTempFile::new()?;
    let tmp_path = crate::paths::path_str(tmp.path());
    let popts = PackageOptions {
        template_file: opts.template_file.clone(),
        s3_bucket: s3_bucket.clone(),
        image_repository: opts.image_repository.clone(),
        image_repositories: image_repositories.clone(),
        s3_prefix: opts.s3_prefix.clone(),
        kms_key_id: opts.kms_key_id.clone(),
        output_template_file: Some(tmp_path.clone()),
        use_json: opts.use_json,
        force_upload: opts.force_upload,
        no_progressbar: opts.no_progressbar || json_mode,
        metadata: opts.metadata.clone(),
        signing_profiles: opts.signing_profiles.clone(),
        resolve_s3: false,
        region: opts.region.clone(),
        on_deploy: true,
        cwd: opts.cwd.clone(),
        language_extensions: opts.language_extensions,
        parameter_overrides: opts
            .parameter_overrides
            .iter()
            .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
            .collect(),
    };
    package::package(&popts, &clients.package, console).await?;

    let poll_delay = opts
        .poll_delay
        .or_else(|| {
            std::env::var("SAM_CLI_POLL_DELAY")
                .ok()
                .and_then(|v| v.parse().ok())
        })
        .filter(|d: &f64| *d > 0.0)
        .unwrap_or(5.0);

    // DeployContext.run
    let template_str = std::fs::read_to_string(&tmp_path)?;
    let template =
        match sam_template::yaml::load_template(&template_str, sam_template::LoadMode::Cli) {
            Ok(Value::Object(m)) => m,
            _ => {
                return Err(DeployError::DeployFailed {
                    stack_name: opts.stack_name.clone(),
                    msg: format!("{tmp_path} not in required format"),
                })
            }
        };
    let parameters = merge_parameters(&template, &opts.parameter_overrides);
    if template_str.len() > MAX_TEMPLATE_SIZE && s3_bucket.is_none() {
        return Err(DeployError::DeployBucketRequired);
    }
    // `region = s3_client._client_config.region_name if s3_client else self.region`.
    let shown_region = if s3_bucket.is_some() {
        opts.region.clone()
    } else {
        opts.region_flag.clone()
    };
    let s3_uploader = s3_bucket.as_ref().map(|b| {
        let mut u = S3Uploader::new(
            clients.package.s3.clone(),
            Some(b.clone()),
            opts.s3_prefix.clone(),
            console.clone(),
        );
        u.kms_key_id = opts.kms_key_id.clone();
        u.force_upload = opts.force_upload;
        u.no_progressbar = json_mode || opts.no_progressbar;
        u
    });
    let mut deployer = Deployer::new(clients.cloudformation.clone(), console.clone());
    deployer.client_sleep = poll_delay;
    deployer.output_mode = opts.output;
    deployer.clock = clients.clock.clone();
    if !json_mode {
        let shown = hide_noecho_parameter_overrides(&template, &opts.parameter_overrides);
        let repo = if !image_repositories.is_empty() {
            Some(json!(image_repositories))
        } else {
            opts.image_repository.clone().map(Value::String)
        };
        print_deploy_args(
            console,
            &opts.stack_name,
            s3_bucket.as_deref(),
            repo,
            shown_region.as_deref(),
            opts.capabilities.as_deref(),
            &shown,
            opts.confirm_changeset,
            (!opts.signing_profiles_none).then_some(&opts.signing_profiles),
            opts.disable_rollback,
        );
    }
    let tags: Vec<Tag> = opts
        .tags
        .iter()
        .map(|(k, v)| Tag {
            key: k.clone(),
            value: v.clone(),
        })
        .collect();

    // DeployContext.deploy
    for (resource, has_auth) in auth_per_resource(&template) {
        if !has_auth {
            if json_mode {
                console.echo(&py_json(&json!({"type": "warning", "message": "no authentication", "resource": resource})));
            } else {
                console.echo(&format!("{resource} has no authentication."));
            }
        }
    }
    let deployment_config = opts.express.then(|| DeploymentConfig {
        mode: "EXPRESS".into(),
        disable_rollback: Some(opts.disable_rollback),
    });
    let stack_name = opts.stack_name.as_str();
    let run = async {
        let result = deployer
            .create_and_wait_for_changeset(
                stack_name,
                &template_str,
                &parameters,
                opts.capabilities.as_deref(),
                opts.role_arn.as_deref(),
                opts.notification_arns.as_deref(),
                s3_uploader.as_ref(),
                &tags,
                deployment_config,
            )
            .await?;
        if !json_mode {
            console.echo(&format!(
                "\nChangeset created successfully. {}\n",
                result.id
            ));
        }
        if opts.no_execute_changeset {
            if json_mode {
                console.echo(&py_json(
                    &json!({"type": "result", "status": "changeset_created", "changeset_id": result.id}),
                ));
            }
            return Ok(DeployOutcome::ChangesetCreated {
                changeset_id: result.id,
            });
        }
        if opts.confirm_changeset {
            let header = "\nPreviewing CloudFormation changeset before deployment";
            console.echo(header);
            console.echo(&"=".repeat(header.len()));
            if !console
                .confirm_checked("Deploy this changeset?")
                .ok_or(DeployError::Aborted)?
            {
                return Ok(DeployOutcome::Declined {
                    changeset_id: result.id,
                });
            }
        }
        let marker = deployer.get_last_event_time(stack_name, 0).await;
        deployer
            .execute_changeset(&result.id, stack_name, opts.disable_rollback, opts.express)
            .await?;
        deployer
            .wait_for_execute(
                stack_name,
                &result.changeset_type,
                opts.disable_rollback,
                opts.on_failure,
                marker,
                opts.max_wait_duration,
            )
            .await?;
        let region = shown_region.clone().unwrap_or_else(|| "None".into());
        if json_mode {
            console.echo(&py_json(&json!({
                "type": "result", "status": "success", "stack_name": stack_name,
                "region": region, "changeset_id": result.id, "express": opts.express
            })));
        } else {
            console.echo(&format!(
                "\nSuccessfully created/updated stack - {stack_name} in {region}\n"
            ));
            if opts.express {
                console.echo("\nDeployed with CloudFormation Express mode. Resources may still be stabilizing in the background.");
            }
        }
        Ok(DeployOutcome::Deployed {
            changeset_id: result.id,
        })
    };
    match run.await {
        Ok(o) => Ok(o),
        Err(e @ DeployError::ChangeEmpty { .. }) => {
            if opts.fail_on_empty_changeset {
                return Err(e);
            }
            if json_mode {
                console.echo(&py_json(
                    &json!({"type": "result", "status": "no_changes", "message": e.to_string()}),
                ));
            } else {
                console.echo(&e.to_string());
            }
            Ok(DeployOutcome::NoChanges)
        }
        Err(e @ DeployError::DeployFailed { .. }) => {
            if opts.on_failure == FailureMode::Delete {
                deployer.rollback_delete_stack(stack_name).await?;
            }
            Err(e)
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // tests/unit/commands/deploy/test_deploy_context.py::test_merge_parameters
    #[test]
    fn merge_parameters_marks_missing_as_previous() {
        let t = json!({"Parameters": {"A": {"Type": "String"}, "B": {"Type": "String"}}});
        let mut o = IndexMap::new();
        o.insert("A".to_string(), "1".to_string());
        let p = merge_parameters(t.as_object().unwrap(), &o);
        assert_eq!(
            serde_json::to_value(&p).unwrap(),
            json!([
                {"ParameterKey": "A", "ParameterValue": "1"},
                {"ParameterKey": "B", "UsePreviousValue": true}
            ])
        );
        assert!(merge_parameters(json!({}).as_object().unwrap(), &o).is_empty());
    }

    // tests/unit/commands/deploy/test_utils.py::test_hide_noecho_parameter_overrides
    #[test]
    fn noecho_is_masked() {
        let t = json!({"Parameters": {"Secret": {"Type": "String", "NoEcho": true}, "P": {"Type": "String"}}});
        let mut o = IndexMap::new();
        o.insert("Secret".to_string(), "s".to_string());
        o.insert("P".to_string(), "p".to_string());
        let h = hide_noecho_parameter_overrides(t.as_object().unwrap(), &o);
        assert_eq!(h["Secret"], "*****");
        assert_eq!(h["P"], "p");
    }

    #[test]
    fn auth_detection() {
        let t = json!({"Resources": {
            "F": {"Type": "AWS::Serverless::Function", "Properties": {"Events": {
                "E": {"Type": "Api", "Properties": {"Path": "/", "Method": "get"}}
            }, "FunctionUrlConfig": {"AuthType": "AWS_IAM"}}},
            "G": {"Type": "AWS::Serverless::Function", "Properties": {"Events": {
                "E": {"Type": "Api", "Properties": {"RestApiId": {"Ref": "Api"}}}
            }}},
            "Api": {"Type": "AWS::Serverless::Api", "Properties": {"Auth": {"DefaultAuthorizer": "X"}}}
        }});
        assert_eq!(
            auth_per_resource(t.as_object().unwrap()),
            [
                ("F".to_string(), false),
                ("F Function Url".to_string(), true),
                ("G".to_string(), true)
            ]
        );
    }
}
