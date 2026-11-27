//! The Terraform prepare hook of sam-rs (`--hook-name terraform`), ported from
//! `samcli/hook_packages/terraform` of aws-sam-cli 1.174.1.
//!
//! [`prepare`] (`hooks/prepare/hook.py::prepare`) runs `terraform init` / `plan` / `show
//! -json` (or reads `--terraform-plan-file`), translates the plan into a CloudFormation
//! metadata template, and, for projects with `sam_metadata_*` null resources, writes a
//! Makefile that builds each Lambda resource with `copy_terraform_built_artifacts.py`.
//!
//! Modules (upstream in parentheses):
//! - [`translate`] (`translate.py`), [`property_builder`] (`property_builder.py`),
//! - [`linking`] (`resource_linking.py`, `resources/resource_links.py`),
//! - [`apigw`] (`resources/apigw.py`), [`enrich`] (`enrich.py`),
//! - [`makefile`] (`makefile_generator.py`), [`subprocess`] (`lib/utils/subprocess_utils.py`),
//! - [`utils`] (`lib/utils.py`, `utilities.py`), [`types`] (`types.py`),
//!   [`error`] (`lib/hook/exceptions.py`, `prepare/exceptions.py`).
//!
//! Safety: the hook runs only the local `terraform` and `python*` executables from PATH;
//! it never contacts AWS itself.
//!
//! Known differences from upstream (review r10/w4):
//! - Plan values go through `serde_json` without arbitrary precision: an integer beyond
//!   `u64`/`i64` becomes a float (`12345678901234567890123` -> `1.2345678901234568e+22`),
//!   and `NaN`/`Infinity`, which Python's `json` accepts, fail to parse or stay as the raw
//!   OpenAPI body string. Terraform emits neither. Upgrade: a workspace-wide
//!   `arbitrary_precision` (it changes every crate's numbers) or a plan-only number type.
//! - Logical ids keep characters `char::is_alphanumeric` accepts and `str.isalnum` does not
//!   (combining marks such as U+0345); see [`utils`].
//! - Plans upstream crashes on (AttributeError/TypeError or a PrepareHookException) are
//!   translated: a block attribute given as an expression (`image_config = var.ic`), an
//!   Image function with `filename`, `"triggers": null`, a numeric `original_source_code`.
//! - `py/zip.py` (copied into the build Makefile's tool dir) is upstream's verbatim and has
//!   upstream's chained-symlink zip-slip; it runs only at `sam build` on archives terraform
//!   produced. sam-rs's own extraction (`sam_local::unzip`) refuses those archives.

pub mod apigw;
pub mod constants;
pub mod enrich;
pub mod error;
pub mod linking;
pub mod makefile;
pub mod property_builder;
mod pyfmt;
pub mod subprocess;
pub mod translate;
pub mod types;
pub mod utils;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

pub use error::PrepareError;

use crate::constants::cfn_code_property;
use crate::error::{os_error, py_os_error, LINE_SEP};
use crate::pyfmt::{isabs, normpath, os_join, pathlib_join};
use crate::subprocess::invoke_subprocess_with_loading_pattern;
use crate::translate::{translate_to_cfn, TranslateContext};

const TERRAFORM_METADATA_FILE: &str = "template.json";
const HOOK_METADATA_KEY: &str = "AWS::SAM::Hook";

const TF_CLOUD_LINK: &str = "https://docs.aws.amazon.com/serverless-application-model/latest\
/developerguide/gs-terraform-support.html#gs-terraform-support-cloud";
const TF_CLOUD_EXCEPTION_MESSAGE: &str =
    "Terraform Cloud does not support saving the generated execution plan";

const TF_BLOCKED_ARGUMENTS: [&str; 2] = ["-target", "-destroy"];
const TF_ENVIRONMENT_VARIABLE_DELIM: char = '=';
const TF_ENVIRONMENT_VARIABLES: [&str; 3] =
    ["TF_CLI_ARGS", "TF_CLI_ARGS_plan", "TF_CLI_ARGS_apply"];

/// The hook parameters (`hook_wrapper`'s `params` dict).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrepareParams {
    /// `IACProjectPath` (the command's cwd).
    pub iac_project_path: PathBuf,
    /// `OutputDirPath` (`<cwd>/.aws-sam-iacs/iacs_metadata`).
    pub output_dir_path: PathBuf,
    /// `Debug`: the log level is DEBUG (stream terraform output instead of loading dots).
    pub debug: bool,
    /// `Profile` (unused by the Terraform hook, as upstream).
    pub profile: Option<String>,
    /// `Region` (unused by the Terraform hook, as upstream).
    pub region: Option<String>,
    /// `SkipPrepareInfra`.
    pub skip_prepare_infra: bool,
    /// `PlanFile` (`--terraform-plan-file`).
    pub plan_file: Option<PathBuf>,
    /// `ProjectRootDir` (`--terraform-project-root-path`).
    pub project_root_dir: Option<PathBuf>,
    /// `MountSymlinks`.
    pub mount_symlinks: bool,
}

fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn cwd() -> String {
    std::env::current_dir()
        .map(|p| path_str(&p))
        .unwrap_or_else(|_| ".".into())
}

/// `hook.prepare(params)`: prepares the Terraform application and returns the metadata
/// file path (`<output>/template.json`).
pub fn prepare(p: &PrepareParams) -> Result<PathBuf, PrepareError> {
    prepare_with(p, None)
}

/// [`prepare`] with the Makefile's python command fixed (tests); `None` probes PATH.
pub fn prepare_with(
    p: &PrepareParams,
    python_command_name: Option<&str>,
) -> Result<PathBuf, PrepareError> {
    let output_dir_path = path_str(&p.output_dir_path);
    let mut terraform_application_dir = if p.iac_project_path.as_os_str().is_empty() {
        cwd()
    } else {
        path_str(&p.iac_project_path)
    };
    let mut project_root_dir = p
        .project_root_dir
        .as_deref()
        .map(path_str)
        .unwrap_or_else(|| terraform_application_dir.clone());

    if output_dir_path.is_empty() {
        return Err(PrepareError::Prepare(
            "OutputDirPath was not supplied".into(),
        ));
    }

    validate_environment_variables()?;

    tracing::debug!(
        "Normalize the terraform application root module directory path {}",
        terraform_application_dir
    );
    if !isabs(&terraform_application_dir) {
        terraform_application_dir = normpath(&os_join(&cwd(), &terraform_application_dir));
        tracing::debug!(
            "The normalized terraform application root module directory path {}",
            terraform_application_dir
        );
    }
    tracing::debug!(
        "Normalize the project root directory path {}",
        project_root_dir
    );
    if !isabs(&project_root_dir) {
        project_root_dir = normpath(&os_join(&cwd(), &project_root_dir));
        tracing::debug!(
            "The normalized project root directory path {}",
            project_root_dir
        );
    }
    tracing::debug!("Normalize the OutputDirPath {}", output_dir_path);
    let output_dir_path = if isabs(&output_dir_path) {
        output_dir_path
    } else {
        let normalized = normpath(&os_join(&terraform_application_dir, &output_dir_path));
        tracing::debug!("The normalized OutputDirPath value is {}", normalized);
        normalized
    };

    let metadata_file_path = os_join(&output_dir_path, TERRAFORM_METADATA_FILE);

    if p.skip_prepare_infra && Path::new(&metadata_file_path).exists() {
        tracing::info!(
            "Skipping preparation stage, the metadata file already exists at {}",
            metadata_file_path
        );
        return Ok(PathBuf::from(metadata_file_path));
    }

    let tf_json = match &p.plan_file {
        None => generate_plan_file(p.skip_prepare_infra, &terraform_application_dir, p.debug)?,
        Some(plan_file) => {
            tracing::info!("Using provided plan file: {}", plan_file.display());
            let text = std::fs::read(plan_file).map_err(|e| os_error(&e, plan_file))?;
            serde_json::from_slice(&text)
                .map_err(|e| PrepareError::unexpected("JSONDecodeError", json_decode_error(&e)))?
        }
    };

    tracing::info!("Generating metadata file");
    let mut cfn_dict = translate_to_cfn(
        &tf_json,
        &TranslateContext {
            output_directory_path: &output_dir_path,
            terraform_application_dir: &terraform_application_dir,
            project_root_dir: &project_root_dir,
            mount_symlinks: p.mount_symlinks,
            python_command_name,
        },
    )?;

    if let Some(Value::Object(resources)) = cfn_dict.get_mut("Resources") {
        if !resources.is_empty() {
            update_resources_paths(resources, &terraform_application_dir);
        }
    }

    let obj = cfn_dict
        .as_object_mut()
        .expect("translate_to_cfn returns an object");
    if !obj
        .get("Metadata")
        .is_some_and(|m| m.as_object().is_some_and(|m| !m.is_empty()))
    {
        obj.insert("Metadata".into(), json!({}));
    }
    if let Some(Value::Object(m)) = obj.get_mut("Metadata") {
        m.insert(HOOK_METADATA_KEY.into(), json!({"HookName": "terraform"}));
    }

    let out = Path::new(&output_dir_path);
    if !out.exists() {
        std::fs::create_dir_all(out).map_err(|e| os_error(&e, out))?;
    }
    tracing::info!(
        "Finished generating metadata file. Storing in {}",
        metadata_file_path
    );
    let content = sam_template::pyjson::dumps(&cfn_dict, &Default::default());
    std::fs::write(&metadata_file_path, content)
        .map_err(|e| os_error(&e, Path::new(&metadata_file_path)))?;
    Ok(PathBuf::from(metadata_file_path))
}

/// `str(JSONDecodeError)`-like text for an unparsable plan.
fn json_decode_error(e: &serde_json::Error) -> String {
    format!("{e}")
}

/// `_update_resources_paths`: relative code paths become absolute under the Terraform
/// application directory (Terraform resolves them from there, SAM from the template).
fn update_resources_paths(
    resources: &mut serde_json::Map<String, Value>,
    terraform_application_dir: &str,
) {
    for resource in resources.values_mut() {
        let Some(attr) = resource
            .get("Type")
            .and_then(Value::as_str)
            .and_then(cfn_code_property)
        else {
            continue;
        };
        let Some(props) = resource
            .get_mut("Properties")
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        if let Some(Value::String(path)) = props.get(attr) {
            if !isabs(path) {
                let joined = pathlib_join(terraform_application_dir, path);
                props.insert(attr.to_string(), Value::String(joined));
            }
        }
    }
}

/// `_generate_plan_file`: `terraform init`, `terraform plan -out <tmp>`, `terraform show
/// -json <tmp>`.
fn generate_plan_file(
    skip_prepare_infra: bool,
    terraform_application_dir: &str,
    debug: bool,
) -> Result<Value, PrepareError> {
    if skip_prepare_infra {
        tracing::info!(
            "The option to skip infrastructure preparation was provided, but AWS SAM CLI could not find \
             the metadata file. Preparing anyways.{LINE_SEP}Initializing Terraform application"
        );
    } else {
        tracing::info!("Initializing Terraform application");
    }
    let cwd = Path::new(terraform_application_dir);
    let loading_error = |e: subprocess::LoadingPatternError| {
        if e.message.contains(TF_CLOUD_EXCEPTION_MESSAGE) {
            PrepareError::TerraformCloud(tf_cloud_help_message())
        } else {
            PrepareError::Prepare(format!(
                "Error occurred when invoking a process:\n{}",
                e.message
            ))
        }
    };
    let args = |a: &[&str]| -> Vec<String> { a.iter().map(|s| s.to_string()).collect() };
    invoke_subprocess_with_loading_pattern(
        &args(&["terraform", "init", "-input=false"]),
        cwd,
        debug,
    )
    .map_err(loading_error)?;

    tracing::info!("Creating terraform plan and getting JSON output");
    // osutils.tempfile_platform_independent(): a closed named temp file, removed afterwards
    let temp = tempfile::Builder::new()
        .prefix("tmp")
        .rand_bytes(8)
        .tempfile()
        .map_err(|e| PrepareError::Prepare(format!("OSError: {}", py_os_error(&e, None))))?;
    let temp_name = path_str(temp.path());
    invoke_subprocess_with_loading_pattern(
        &args(&["terraform", "plan", "-out", &temp_name, "-input=false"]),
        cwd,
        debug,
    )
    .map_err(loading_error)?;

    let show_args = args(&["terraform", "show", "-json", &temp_name]);
    let output = Command::new("terraform")
        .args(&show_args[1..])
        .current_dir(cwd)
        .stdin(Stdio::inherit())
        .output()
        .map_err(|e| {
            let filename = (e.kind() == std::io::ErrorKind::NotFound).then_some("terraform");
            PrepareError::Prepare(format!("OSError: {}", py_os_error(&e, filename)))
        })?;
    drop(temp);
    if !output.status.success() {
        let stderr_output = String::from_utf8_lossy(&output.stderr).into_owned();
        tracing::debug!(
            "Error running terraform command: \ncmd: {} \nstdout: {} \nstderr: {} \n",
            subprocess::repr_args(&show_args),
            py_bytes_repr(&output.stdout),
            stderr_output
        );
        return Err(PrepareError::Prepare(format!(
            "There was an error while preparing the Terraform application.\n{stderr_output}"
        )));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|e| PrepareError::unexpected("JSONDecodeError", json_decode_error(&e)))
}

/// A `bytes` repr good enough for the debug log (`b'...'`).
fn py_bytes_repr(b: &[u8]) -> String {
    format!("b{}", crate::pyfmt::repr_str(&String::from_utf8_lossy(b)))
}

/// `TF_CLOUD_HELP_MESSAGE`.
fn tf_cloud_help_message() -> String {
    format!(
        "Terraform Cloud does not currently support generating local plan \
         files that AWS SAM CLI uses to parse the Terraform project.\n\
         To use AWS SAM CLI with Terraform Cloud applications, provide \
         a plan file using the --terraform-plan-file flag.\n\n\
         For more information, follow the link: {TF_CLOUD_LINK}"
    )
}

/// `_validate_environment_variables`: `TF_CLI_ARGS*` must not carry `-target`/`-destroy`.
fn validate_environment_variables() -> Result<(), PrepareError> {
    // `os.environ` keeps a non-UTF-8 value (surrogate-escaped), so it is still checked.
    validate_environment_variables_with(|k| {
        std::env::var_os(k).map(|v| v.to_string_lossy().into_owned())
    })
}

fn validate_environment_variables_with(
    env: impl Fn(&str) -> Option<String>,
) -> Result<(), PrepareError> {
    for env_var in TF_ENVIRONMENT_VARIABLES {
        let value = env(env_var).unwrap_or_default();
        let blocked = value.split(' ').any(|argument| {
            let cleaned = argument.trim();
            let cleaned = cleaned
                .split(TF_ENVIRONMENT_VARIABLE_DELIM)
                .next()
                .unwrap_or("");
            TF_BLOCKED_ARGUMENTS.contains(&cleaned)
        });
        if blocked {
            return Err(PrepareError::UnallowedEnvironmentVariableArgument(format!(
                "Environment variable '{env_var}' contains a blocked argument, please validate it does not contain: \
                 ['-target', '-destroy']"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
