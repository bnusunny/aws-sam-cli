//! `python_uv` workflow (`PythonUvBuilder`). Upstream: `workflows/python_uv/{workflow,actions}.py`.

pub mod packager;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;
use tracing::{info, warn};

use crate::actions::{
    Action, CleanUpAction, CopyDependenciesAction, CopySourceAction, DependencyManager, Purpose,
};
use crate::error::{ActionError, LambdaBuilderError};
use crate::workflow::{
    BinaryChecker, BuildDirectory, BuildInSourceSupport, BuildParams, Workflow, WorkflowInfo,
};
use crate::workflows::nodejs_npm_esbuild::py_repr;
use crate::workflows::python_pip::packager::normalize_name;

use packager::{
    detect_uv_manifest, project_name, PythonUvDependencyBuilder, SubprocessUv, UvConfig, UvError,
    UvExec, UvRunner,
};

pub static INFO: WorkflowInfo = WorkflowInfo {
    name: "PythonUvBuilder",
    language: "python",
    dependency_manager: Some("uv"),
    application_framework: None,
    build_in_source_support: BuildInSourceSupport::NotSupported,
    default_build_dir: BuildDirectory::Scratch,
};

pub const EXCLUDED_FILES: &[&str] = &[
    ".aws-sam",
    ".chalice",
    ".git",
    ".gitignore",
    "*.pyc",
    "__pycache__",
    "*.so",
    ".Python",
    "*.egg-info",
    "*.egg",
    "pip-log.txt",
    "pip-delete-this-directory.txt",
    "htmlcov",
    ".tox",
    ".nox",
    ".coverage",
    ".cache",
    ".pytest_cache",
    ".python-version",
    ".mypy_cache",
    ".dmypy.json",
    ".pyre",
    ".env",
    ".venv",
    "venv",
    "venv.bak",
    "env.bak",
    "ENV",
    "env",
    ".uv-cache",
    "uv.lock.bak",
    ".vscode",
    ".idea",
];

#[derive(Clone, Copy, PartialEq)]
enum OptionType {
    List,
    Bool,
}

/// `UV_OPTIONS`, in upstream's order.
const UV_OPTIONS: &[(&str, OptionType)] = &[
    ("uv_groups", OptionType::List),
    ("uv_extras", OptionType::List),
    ("uv_all_extras", OptionType::Bool),
    ("uv_prune", OptionType::List),
    ("uv_compile_bytecode", OptionType::Bool),
];

const UV_ENV_TRUE: &[&str] = &["1", "true", "t", "yes", "y", "on"];
const UV_ENV_FALSE: &[&str] = &["0", "false", "f", "no", "n", "off"];

/// `_compile_bytecode_from_env`: honour UV_COMPILE_BYTECODE when the option isn't given.
fn compile_bytecode_from_env() -> bool {
    let Ok(value) = std::env::var("UV_COMPILE_BYTECODE") else {
        return false;
    };
    let lower = value.to_lowercase();
    if UV_ENV_FALSE.contains(&lower.as_str()) {
        return false;
    }
    if UV_ENV_TRUE.contains(&lower.as_str()) {
        info!("UV_COMPILE_BYTECODE={value} is set, compiling unchecked-hash bytecode for dependencies");
        return true;
    }
    let all: Vec<&str> = UV_ENV_TRUE.iter().chain(UV_ENV_FALSE).copied().collect();
    warn!(
        "Ignoring UV_COMPILE_BYTECODE={}: expected one of {}",
        crate::utils::py_str_repr(&value),
        all.join(", ")
    );
    false
}

fn fail(reason: String) -> LambdaBuilderError {
    LambdaBuilderError::WorkflowFailed {
        workflow_name: INFO.name.into(),
        action_name: "Validation".into(),
        reason,
    }
}

fn basename(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Array(a) => !a.is_empty(),
        Value::Null => false,
        _ => true,
    }
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|s| s.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// `_uv_config_from_options`: the UvConfig from the `uv_*` build options, rejecting anything invalid.
pub fn uv_config_from_options(
    params: &BuildParams,
    manifest_path: Option<&Path>,
) -> Result<UvConfig, LambdaBuilderError> {
    let empty = serde_json::Map::new();
    let options = params.options.as_ref().unwrap_or(&empty);
    let mut unknown: Vec<&String> = options
        .keys()
        .filter(|k| k.starts_with("uv_") && !UV_OPTIONS.iter().any(|(n, _)| n == k))
        .collect();
    unknown.sort();
    if !unknown.is_empty() {
        let supported: Vec<&str> = UV_OPTIONS.iter().map(|(n, _)| *n).collect();
        return Err(fail(format!(
            "Unknown uv build option(s): {}. Supported: {}",
            unknown
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            supported.join(", ")
        )));
    }
    let mut values: Vec<(&str, Value)> = UV_OPTIONS
        .iter()
        .filter_map(|(k, _)| {
            options
                .get(*k)
                .filter(|v| !v.is_null())
                .map(|v| (*k, v.clone()))
        })
        .collect();
    for (key, value) in &values {
        let kind = UV_OPTIONS.iter().find(|(n, _)| n == key).expect("known").1;
        let valid = match kind {
            OptionType::Bool => value.is_boolean(),
            OptionType::List => value
                .as_array()
                .is_some_and(|a| a.iter().all(|i| i.as_str().is_some_and(|s| !s.is_empty()))),
        };
        if !valid {
            let expected = match kind {
                OptionType::Bool => "true or false",
                OptionType::List => "a list of non-empty strings",
            };
            return Err(fail(format!(
                "Build option {key} must be {expected}, got {}",
                py_repr(value)
            )));
        }
    }
    let get = |values: &[(&str, Value)], k: &str| {
        values.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone())
    };
    if get(&values, "uv_all_extras").is_some_and(|v| truthy(&v))
        && get(&values, "uv_extras").is_some_and(|v| truthy(&v))
    {
        return Err(fail(
            "Build options uv_extras and uv_all_extras cannot be used together".into(),
        ));
    }
    // An explicit uv_compile_bytecode (true or false) wins over the environment.
    if get(&values, "uv_compile_bytecode").is_none() {
        values.push((
            "uv_compile_bytecode",
            Value::Bool(compile_bytecode_from_env()),
        ));
    }
    if !values.iter().any(|(_, v)| truthy(v)) {
        return Ok(UvConfig::default());
    }
    let mut export_options: Vec<&str> = values
        .iter()
        .filter(|(k, v)| *k != "uv_compile_bytecode" && truthy(v))
        .map(|(k, _)| *k)
        .collect();
    export_options.sort();
    let is_pyproject = manifest_path.is_some_and(|m| basename(m) == "pyproject.toml");
    if !export_options.is_empty() && !is_pyproject {
        return Err(fail(format!(
            "Build options {} need a pyproject.toml project, but this build uses {}",
            export_options.join(", "),
            manifest_path
                .map(basename)
                .unwrap_or_else(|| "no manifest".into())
        )));
    }
    let prune = strings(get(&values, "uv_prune").as_ref());
    if !prune.is_empty() {
        if let Some(name) = manifest_path.and_then(project_name) {
            if prune
                .iter()
                .any(|p| normalize_name(p) == normalize_name(&name))
            {
                return Err(fail(format!(
                    "Build option uv_prune cannot name the project being built ({name})"
                )));
            }
        }
    }
    Ok(UvConfig {
        cache_dir: None,
        groups: strings(get(&values, "uv_groups").as_ref()),
        extras: strings(get(&values, "uv_extras").as_ref()),
        all_extras: get(&values, "uv_all_extras").is_some_and(|v| truthy(&v)),
        prune,
        compile_bytecode: get(&values, "uv_compile_bytecode").is_some_and(|v| truthy(&v)),
    })
}

/// Makes the process boundary `PythonUvBuildAction` talks to; tests substitute a fake.
pub type UvFactory = Arc<dyn Fn() -> Result<Box<dyn UvExec>, UvError> + Send + Sync>;

fn subprocess_uv() -> Result<Box<dyn UvExec>, UvError> {
    Ok(Box::new(SubprocessUv::new()?))
}

/// `PythonUvBuildAction` (`ResolveDependencies`)
pub struct PythonUvBuildAction {
    pub target_dir: PathBuf,
    pub scratch_dir: PathBuf,
    pub manifest_path: PathBuf,
    pub runtime: Option<String>,
    pub architecture: String,
    pub config: UvConfig,
    pub uv: UvFactory,
}

impl Action for PythonUvBuildAction {
    fn name(&self) -> &'static str {
        "ResolveDependencies"
    }
    fn purpose(&self) -> Purpose {
        Purpose::ResolveDependencies
    }
    fn description(&self) -> &'static str {
        "Installing dependencies using UV"
    }
    fn execute(&self) -> Result<(), ActionError> {
        // Upstream creates SubprocessUv outside its try: a missing uv is not an ActionFailedError.
        let uv = (self.uv)().map_err(|e| ActionError::Unknown(e.to_string()))?;
        let builder = PythonUvDependencyBuilder {
            runner: UvRunner { uv: uv.as_ref() },
            runtime: self.runtime.clone(),
        };
        builder
            .build_dependencies(
                &self.target_dir,
                &self.scratch_dir,
                &self.manifest_path,
                &self.architecture,
                &self.config,
            )
            .map_err(|e| match e {
                UvError::Other(m) => ActionError::Unknown(m),
                e => ActionError::Failed(e.to_string()),
            })
    }
    fn describe(&self) -> String {
        format!(
            "{} -> {} ({:?})",
            self.manifest_path.display(),
            self.target_dir.display(),
            self.config
        )
    }
}

/// `PythonUvWorkflow`
pub struct PythonUvWorkflow {
    params: BuildParams,
    actions: Vec<Box<dyn Action>>,
    /// The config handed to the build action (upstream tests read `actions[0].config`).
    pub config: UvConfig,
}

impl PythonUvWorkflow {
    pub fn new(params: BuildParams) -> Result<Self, LambdaBuilderError> {
        Self::with_uv(params, Arc::new(subprocess_uv))
    }

    pub fn boxed(params: BuildParams) -> Result<Box<dyn Workflow>, LambdaBuilderError> {
        Ok(Box::new(Self::new(params)?))
    }

    pub fn with_uv(params: BuildParams, uv: UvFactory) -> Result<Self, LambdaBuilderError> {
        // Only warns when build_in_source is requested (NOT_SUPPORTED).
        INFO.select_build_dir(&params, params.build_in_source);
        let p = &params;
        let manifest_path = if p.manifest_path.as_os_str().is_empty() || !p.manifest_path.is_file()
        {
            match detect_uv_manifest(&p.source_dir) {
                Some(m) => {
                    info!("Auto-detected manifest file: {}", m.display());
                    Some(m)
                }
                None => {
                    warn!("No UV-compatible manifest file found (pyproject.toml, requirements.txt). Continuing the build without dependencies.");
                    None
                }
            }
        } else {
            Some(p.manifest_path.clone())
        };
        let config = uv_config_from_options(p, manifest_path.as_deref())?;
        let mut actions: Vec<Box<dyn Action>> = Vec::new();
        if let (Some(manifest), true) = (&manifest_path, p.download_dependencies) {
            if let Some(d) = &p.dependencies_dir {
                actions.push(Box::new(CleanUpAction {
                    target_dir: d.clone(),
                }));
            }
            actions.push(Box::new(PythonUvBuildAction {
                target_dir: p
                    .dependencies_dir
                    .clone()
                    .unwrap_or_else(|| p.artifacts_dir.clone()),
                scratch_dir: p.scratch_dir.clone(),
                manifest_path: manifest.clone(),
                runtime: p.runtime.clone(),
                architecture: p.architecture.clone(),
                config: config.clone(),
                uv,
            }));
        }
        if let (Some(d), true) = (&p.dependencies_dir, p.combine_dependencies) {
            actions.push(Box::new(CopyDependenciesAction {
                deps: DependencyManager {
                    source_dir: p.source_dir.clone(),
                    artifact_dir: d.clone(),
                    dest_dir: p.artifacts_dir.clone(),
                    manifest_dir: None,
                },
                maintain_symlinks: false,
            }));
        }
        actions.push(Box::new(CopySourceAction::new(
            &p.source_dir,
            &p.artifacts_dir,
            EXCLUDED_FILES,
        )));
        Ok(Self {
            params,
            actions,
            config,
        })
    }
}

impl Workflow for PythonUvWorkflow {
    fn info(&self) -> &WorkflowInfo {
        &INFO
    }
    fn params(&self) -> &BuildParams {
        &self.params
    }
    /// No resolvers or validators: uv finds (or downloads) the interpreter itself.
    fn binaries(&self) -> Vec<BinaryChecker> {
        vec![]
    }
    fn actions(&self) -> &[Box<dyn Action>] {
        &self.actions
    }
}

#[cfg(test)]
mod tests;
