//! `nodejs_npm_esbuild` workflow (`NodejsNpmEsbuildBuilder`). Upstream:
//! `workflows/nodejs_npm_esbuild/{workflow,actions,esbuild}.py`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use serde_json::{Map, Value};
use tracing::{debug, warn};

use crate::actions::{
    Action, CleanUpAction, CopySourceAction, DependencyManager, LinkSinglePathAction,
    LinkSourceAction, MoveDependenciesAction, Purpose,
};
use crate::error::{ActionError, LambdaBuilderError};
use crate::utils::{py_str_repr, which};
use crate::workflow::{
    BinaryChecker, BuildDirectory, BuildInSourceSupport, BuildParams, PathResolver,
    RuntimeValidator, Workflow, WorkflowInfo,
};
use crate::workflows::nodejs_npm::{
    can_use_install_links, get_install_action, npm::SubprocessNpm, UNSUPPORTED_NPM_VERSION_MESSAGE,
};

pub static INFO: WorkflowInfo = WorkflowInfo {
    name: "NodejsNpmEsbuildBuilder",
    language: "nodejs",
    dependency_manager: Some("npm-esbuild"),
    application_framework: None,
    build_in_source_support: BuildInSourceSupport::OptionallySupported,
    default_build_dir: BuildDirectory::Scratch,
};

pub const EXCLUDED_FILES: &[&str] = &[".aws-sam", ".git", "node_modules"];
const EXTERNAL_KEY: &str = "external";
/// minimum esbuild version required to use "--external"
pub const MINIMUM_VERSION_FOR_EXTERNAL: &str = "0.14.13";
const NON_CONFIGURABLE_VALUES: &[&str] = &["bundle", "platform", "outdir"];
const ESBUILD_IGNORE_VALUES: &[&str] = &["use_npm_ci", "entry_points"];
const ENTRY_POINTS: &str = "entry_points";

/// `EsbuildExecutionError`
fn esbuild_failed(message: &str) -> String {
    format!("Esbuild Failed: {message}")
}

/// Python `repr()` of a JSON value (dict/list/str/bool/None/number).
/// shortcut: floats use serde's formatting, which differs from Python's repr for exponents
/// (`1e+20`); upgrade if a float ever reaches an error message that matters.
pub fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => py_str_repr(s),
        Value::Array(a) => format!("[{}]", a.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(o) => format!(
            "{{{}}}",
            o.iter()
                .map(|(k, v)| format!("{}: {}", py_str_repr(k), py_repr(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Python `str()` of a JSON value.
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

/// Python `type(v).__name__`.
fn py_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// `pathlib.PurePath(p).suffix != ""`
fn has_suffix(p: &str) -> bool {
    let Some(name) = Path::new(p).file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name.rfind('.').is_some_and(|i| i > 0 && i < name.len() - 1)
}

/// `SubprocessEsbuild`: esbuild looked up at run time (after npm installed it) on the search paths, then PATH.
#[derive(Debug, Clone)]
pub struct SubprocessEsbuild {
    pub executable_search_paths: Vec<PathBuf>,
}

impl SubprocessEsbuild {
    pub fn esbuild_binary(&self) -> Result<PathBuf, String> {
        debug!(
            "checking for esbuild in: {:?}",
            self.executable_search_paths
        );
        which("esbuild", &self.executable_search_paths)
            .into_iter()
            .next()
            .ok_or_else(|| {
                esbuild_failed(
                    "Cannot find esbuild. esbuild must be installed on the host machine to use this feature. \
                     It is recommended to be installed on the PATH, but can also be included as a project dependency.",
                )
            })
    }

    /// Stdout (stripped); `Esbuild Failed: <stderr>` on a non-zero exit (the `Err(Ok(..))` case);
    /// an I/O error starting it is `Err(Err(..))`.
    pub fn run(&self, args: &[String], cwd: &Path) -> Result<String, Result<String, ActionError>> {
        let exe = self.esbuild_binary().map_err(Ok)?;
        debug!("executing Esbuild: {:?} {:?}", exe, args);
        let out = Command::new(&exe)
            .args(args)
            .current_dir(cwd)
            .output()
            .map_err(|e| Err(ActionError::from(e)))?;
        if !out.status.success() {
            return Err(Ok(esbuild_failed(
                String::from_utf8_lossy(&out.stderr).trim(),
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

fn run_failed(r: Result<String, ActionError>) -> ActionError {
    match r {
        Ok(m) => ActionError::Failed(m),
        Err(e) => e,
    }
}

/// `EsbuildCommandBuilder`
pub struct EsbuildCommandBuilder<'a> {
    pub scratch_dir: &'a Path,
    pub artifacts_dir: &'a Path,
    pub bundler_config: &'a Map<String, Value>,
    pub manifest: &'a Path,
    pub command: Vec<String>,
}

fn kebab(k: &str) -> String {
    k.replace('_', "-")
}

impl<'a> EsbuildCommandBuilder<'a> {
    pub fn new(
        scratch_dir: &'a Path,
        artifacts_dir: &'a Path,
        bundler_config: &'a Map<String, Value>,
        manifest: &'a Path,
    ) -> Self {
        Self {
            scratch_dir,
            artifacts_dir,
            bundler_config,
            manifest,
            command: Vec::new(),
        }
    }

    pub fn build_esbuild_args_from_config(&mut self) -> Result<&mut Self, ActionError> {
        let mut args = Vec::new();
        for (key, value) in self.bundler_config {
            if NON_CONFIGURABLE_VALUES.contains(&key.as_str()) {
                debug!("'{key}={value}' was not a used configuration since AWS Lambda Builders sets these values for the code to be correctly consumed by AWS Lambda");
                continue;
            }
            if ESBUILD_IGNORE_VALUES.contains(&key.as_str()) {
                continue;
            }
            match value {
                Value::Bool(true) => args.push(format!("--{}", kebab(key))),
                Value::Bool(false) => {}
                Value::String(s) => args.push(format!("--{}={s}", kebab(key))),
                Value::Array(items) => {
                    args.extend(
                        items
                            .iter()
                            .map(|i| format!("--{}:{}", kebab(key), py_str(i))),
                    );
                }
                // EsbuildCommandError(msg, value): str() of a two-argument exception is its args tuple.
                other => {
                    return Err(ActionError::Failed(format!(
                        "('Failed to determine the type of the configuration: %s', {})",
                        py_repr(other)
                    )))
                }
            }
        }
        debug!("Found the following args in the config: {args:?}");
        self.command.extend(args);
        Ok(self)
    }

    pub fn build_entry_points(&mut self) -> Result<&mut Self, ActionError> {
        let config = py_repr(&Value::Object(self.bundler_config.clone()));
        let Some(entry_points) = self.bundler_config.get(ENTRY_POINTS) else {
            return Err(ActionError::Failed(format!(
                "{ENTRY_POINTS} not set ({config})"
            )));
        };
        let Value::Array(entry_points) = entry_points else {
            return Err(ActionError::Failed(format!(
                "{ENTRY_POINTS} must be a list ({config})"
            )));
        };
        if entry_points.is_empty() {
            return Err(ActionError::Failed(format!(
                "{ENTRY_POINTS} must not be empty ({config})"
            )));
        }
        let mut resolved = Vec::new();
        for ep in entry_points {
            let Value::String(ep) = ep else {
                return Err(ActionError::Unknown(format!(
                    "join() argument must be str, bytes, or os.PathLike object, not '{}'",
                    py_type(ep)
                )));
            };
            let entry_path = self.scratch_dir.join(ep);
            resolved.push(Self::explicit_file_type(ep, &entry_path)?);
        }
        debug!(
            "NODEJS building {resolved:?} using esbuild to {}",
            self.artifacts_dir.display()
        );
        self.command.extend(resolved);
        Ok(self)
    }

    pub fn build_default_values(&mut self) -> &mut Self {
        let mut args = vec![
            "--bundle".to_string(),
            "--platform=node".to_string(),
            format!("--outdir={}", self.artifacts_dir.display()),
        ];
        for (key, default) in [
            ("target", "--target=es2020"),
            ("format", "--format=cjs"),
            ("minify", "--minify"),
        ] {
            if !self.bundler_config.contains_key(key) {
                args.push(default.to_string());
            }
        }
        self.command.extend(args);
        self
    }

    /// Mark every `dependencies` entry of the manifest external.
    pub fn build_with_no_dependencies(&mut self) -> Result<&mut Self, ActionError> {
        let text = std::fs::read_to_string(self.manifest)
            .map_err(|e| crate::utils::py_os_error(e, self.manifest))?;
        let package: Value = serde_json::from_str(&text)
            .map_err(|e| ActionError::Unknown(format!("invalid package.json: {e}")))?;
        match package.get("dependencies") {
            None => {}
            Some(Value::Object(deps)) => self
                .command
                .extend(deps.keys().map(|d| format!("--external:{d}"))),
            Some(other) => {
                return Err(ActionError::Unknown(format!(
                    "'{}' object has no attribute 'keys'",
                    py_type(other)
                )))
            }
        }
        Ok(self)
    }

    fn explicit_file_type(entry_point: &str, entry_path: &Path) -> Result<String, ActionError> {
        if has_suffix(entry_point) {
            if entry_path.is_file() {
                return Ok(entry_point.to_string());
            }
        } else {
            for ext in [".ts", ".js"] {
                let mut p = entry_path.as_os_str().to_owned();
                p.push(ext);
                if Path::new(&p).is_file() {
                    return Ok(format!("{entry_point}{ext}"));
                }
            }
        }
        Err(ActionError::Failed(format!(
            "entry point {} does not exist",
            entry_path.display()
        )))
    }
}

/// `_get_version_tuple`, with Python's error text for a non-integer part.
fn version_tuple(v: &str) -> Result<Vec<i64>, String> {
    v.split('.')
        .map(|p| {
            p.trim()
                .parse::<i64>()
                .map_err(|_| format!("invalid literal for int() with base 10: {}", py_str_repr(p)))
        })
        .collect()
}

/// `check_minimum_esbuild_version`
pub fn check_minimum_esbuild_version(
    minimum: &str,
    working_directory: &Path,
    esbuild: &SubprocessEsbuild,
) -> Result<(), ActionError> {
    let version = esbuild
        .run(&["--version".to_string()], working_directory)
        .map_err(run_failed)?;
    debug!("Found esbuild with version: {version}");
    let parse = |v: &str| {
        version_tuple(v)
            .map_err(|e| ActionError::Failed(format!("Unable to parse esbuild version: {e}")))
    };
    if parse(&version)? < parse(minimum)? {
        return Err(ActionError::Failed(format!(
            "Unsupported esbuild version. To use a dependency layer, the esbuild version must be at least {minimum}. Version found: {version}"
        )));
    }
    Ok(())
}

/// `EsbuildBundleAction` (`EsbuildBundle`)
pub struct EsbuildBundleAction {
    pub working_directory: PathBuf,
    pub output_directory: PathBuf,
    pub bundler_config: Map<String, Value>,
    pub esbuild: Arc<SubprocessEsbuild>,
    pub manifest: PathBuf,
    pub skip_deps: bool,
}

impl EsbuildBundleAction {
    /// `_should_bundle_deps_externally`: Python `in` against whatever `external` holds.
    fn should_bundle_deps_externally(&self) -> Result<bool, ActionError> {
        if self.skip_deps {
            return Ok(true);
        }
        const ALL: &str = "./node_modules/*";
        Ok(match self.bundler_config.get(EXTERNAL_KEY) {
            None => false,
            Some(Value::Array(a)) => a.iter().any(|v| v.as_str() == Some(ALL)),
            Some(Value::String(s)) => s.contains(ALL),
            Some(Value::Object(o)) => o.contains_key(ALL),
            Some(other) => {
                return Err(ActionError::Unknown(format!(
                    "argument of type '{}' is not iterable",
                    py_type(other)
                )))
            }
        })
    }

    pub fn command(&self) -> Result<Vec<String>, ActionError> {
        let mut config = self.bundler_config.clone();
        let external = self.should_bundle_deps_externally()?;
        let mut prefix = Vec::new();
        if external {
            check_minimum_esbuild_version(
                MINIMUM_VERSION_FOR_EXTERNAL,
                &self.working_directory,
                &self.esbuild,
            )?;
            let mut b = EsbuildCommandBuilder::new(
                &self.working_directory,
                &self.output_directory,
                &config,
                &self.manifest,
            );
            b.build_with_no_dependencies()?;
            prefix = b.command;
            // Already marking everything as external.
            config.shift_remove(EXTERNAL_KEY);
        }
        let mut b = EsbuildCommandBuilder::new(
            &self.working_directory,
            &self.output_directory,
            &config,
            &self.manifest,
        );
        b.command = prefix;
        b.build_entry_points()?
            .build_default_values()
            .build_esbuild_args_from_config()?;
        Ok(b.command)
    }
}

impl Action for EsbuildBundleAction {
    fn name(&self) -> &'static str {
        "EsbuildBundle"
    }
    fn purpose(&self) -> Purpose {
        Purpose::CopySource
    }
    fn description(&self) -> &'static str {
        "Packaging source using Esbuild"
    }
    fn execute(&self) -> Result<(), ActionError> {
        let args = self.command()?;
        self.esbuild
            .run(&args, &self.working_directory)
            .map(|_| ())
            .map_err(run_failed)
    }
    fn describe(&self) -> String {
        format!(
            "{} -> {} (skip_deps {})",
            self.working_directory.display(),
            self.output_directory.display(),
            self.skip_deps
        )
    }
}

/// `NodejsNpmEsbuildWorkflow`
pub struct NodejsNpmEsbuildWorkflow {
    params: BuildParams,
    pub build_dir: PathBuf,
    actions: Vec<Box<dyn Action>>,
}

/// `npm root` in the build dir: esbuild installed as a project dependency lands in its `.bin`.
fn npm_bin_path(npm: &SubprocessNpm, build_dir: &Path) -> Result<PathBuf, LambdaBuilderError> {
    let exe = if cfg!(windows) { "npm.cmd" } else { "npm" };
    let missing = || {
        LambdaBuilderError::Other(esbuild_failed(
            "The esbuild workflow couldn't find npm installed on your system.",
        ))
    };
    // Popen raises FileNotFoundError for a missing executable or a missing cwd.
    if npm.npm_exe.is_none() && which(exe, &[]).is_empty() || !build_dir.is_dir() {
        return Err(missing());
    }
    let root = npm.run(&["root"], Some(build_dir))?;
    Ok(Path::new(&root).join(".bin"))
}

impl NodejsNpmEsbuildWorkflow {
    pub fn new(params: BuildParams) -> Result<Self, LambdaBuilderError> {
        Self::with_npm(params, Arc::new(SubprocessNpm::new()))
    }

    pub fn boxed(params: BuildParams) -> Result<Box<dyn Workflow>, LambdaBuilderError> {
        Ok(Box::new(Self::new(params)?))
    }

    pub fn with_npm(
        params: BuildParams,
        npm: Arc<SubprocessNpm>,
    ) -> Result<Self, LambdaBuilderError> {
        let mut build_dir = INFO.select_build_dir(&params, params.build_in_source);
        let p = &params;
        let mut search_paths = vec![npm_bin_path(&npm, &build_dir)?];
        search_paths.extend(p.search_paths().iter().cloned());
        let esbuild = Arc::new(SubprocessEsbuild {
            executable_search_paths: search_paths,
        });
        let manifest_dir = p
            .manifest_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let mut in_source = build_dir == p.source_dir;
        let external_manifest = manifest_dir != p.source_dir;
        // `get_build_properties`: the options when they are a non-empty dict.
        let bundler_config = p.options.clone().unwrap_or_default();
        let bundle = |working_directory: &Path, skip_deps: bool| -> Box<dyn Action> {
            Box::new(EsbuildBundleAction {
                working_directory: working_directory.to_path_buf(),
                output_directory: p.artifacts_dir.clone(),
                bundler_config: bundler_config.clone(),
                esbuild: esbuild.clone(),
                manifest: p.manifest_path.clone(),
                skip_deps,
            })
        };
        let mut actions: Vec<Box<dyn Action>> = Vec::new();
        if !p.manifest_path.is_file() {
            warn!("package.json file not found. Bundling source without installing dependencies.");
            actions.push(bundle(&p.source_dir, false));
            return Ok(Self {
                params: params.clone(),
                build_dir,
                actions,
            });
        }
        if !p.download_dependencies && p.dependencies_dir.is_none() && !in_source {
            return Err(LambdaBuilderError::Other(esbuild_failed(
                "Lambda Builders was unable to find the location of the dependencies since a \
                 dependencies directory was not provided and downloading dependencies is disabled.",
            )));
        }
        if !in_source {
            actions.push(Box::new(CopySourceAction::new(
                &p.source_dir,
                &build_dir,
                EXCLUDED_FILES,
            )));
            if external_manifest {
                actions.push(Box::new(CopySourceAction::new(
                    &manifest_dir,
                    &build_dir,
                    EXCLUDED_FILES,
                )));
            }
        }
        if p.download_dependencies {
            if in_source && !can_use_install_links(&npm)? {
                warn!("{UNSUPPORTED_NPM_VERSION_MESSAGE}");
                in_source = false;
                build_dir = INFO.select_build_dir(p, Some(false));
            }
            let install_dir = if in_source && external_manifest {
                manifest_dir.clone()
            } else {
                build_dir.clone()
            };
            actions.push(Box::new(get_install_action(
                &p.source_dir,
                &install_dir,
                &npm,
                p.options.as_ref(),
                in_source,
                &p.experimental_flags,
                true,
            )));
            if in_source && external_manifest {
                actions.push(Box::new(LinkSinglePathAction {
                    source: manifest_dir.join("node_modules"),
                    dest: p.source_dir.join("node_modules"),
                }));
            }
        }
        let bundle_action = bundle(&build_dir, !p.combine_dependencies);
        match &p.dependencies_dir {
            Some(deps_dir) if !in_source => {
                if p.download_dependencies {
                    actions.push(bundle_action);
                    actions.push(Box::new(CleanUpAction {
                        target_dir: deps_dir.clone(),
                    }));
                    actions.push(Box::new(MoveDependenciesAction {
                        deps: DependencyManager {
                            source_dir: p.source_dir.clone(),
                            artifact_dir: p.scratch_dir.clone(),
                            dest_dir: deps_dir.clone(),
                            manifest_dir: Some(manifest_dir.clone()),
                        },
                    }));
                } else {
                    actions.push(Box::new(LinkSourceAction {
                        source_dir: deps_dir.clone(),
                        dest_dir: p.scratch_dir.clone(),
                    }));
                    actions.push(bundle_action);
                }
            }
            _ => actions.push(bundle_action),
        }
        Ok(Self {
            params: params.clone(),
            build_dir,
            actions,
        })
    }
}

impl Workflow for NodejsNpmEsbuildWorkflow {
    fn info(&self) -> &WorkflowInfo {
        &INFO
    }
    fn params(&self) -> &BuildParams {
        &self.params
    }
    /// Upstream overrides only the resolver (`npm`, without the search paths).
    fn binaries(&self) -> Vec<BinaryChecker> {
        vec![BinaryChecker {
            resolver: PathResolver {
                binary: "npm".into(),
                runtime: self.params.runtime.clone(),
                additional_binaries: vec![],
                executable_search_paths: vec![],
            },
            validator: Box::new(RuntimeValidator {
                runtime: self.params.runtime.clone(),
                architecture: self.params.architecture.clone(),
            }),
        }]
    }
    fn actions(&self) -> &[Box<dyn Action>] {
        &self.actions
    }
}

#[cfg(test)]
mod tests;
