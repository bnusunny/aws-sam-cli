//! The workflow contract. Upstream: `workflow.py` (`BaseWorkflow`, `sanitize`), `path_resolver.py`,
//! `validator.py`, `binary_path.py`.
//!
//! As upstream, the action list is fixed when a workflow is constructed (from the build parameters
//! and file-system / tool probes) and then executed linearly by [`run`]. Binaries are resolved and
//! validated by [`run`] before the first action, with upstream's error wording.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tracing::{debug, info, warn};

use crate::actions::Action;
use crate::error::{ActionError, LambdaBuilderError};
use crate::runtimes::{runtime_architectures, Architecture};
use crate::utils::{py_list_repr, which};

/// Upstream `Capability(language, dependency_manager, application_framework)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Capability {
    pub language: Option<String>,
    pub dependency_manager: Option<String>,
    pub application_framework: Option<String>,
}

impl Capability {
    pub fn new(
        language: &str,
        dependency_manager: Option<&str>,
        application_framework: Option<&str>,
    ) -> Self {
        Self {
            language: Some(language.to_string()),
            dependency_manager: dependency_manager.map(str::to_string),
            application_framework: application_framework.map(str::to_string),
        }
    }

    /// Registry key: `"{language}_{dependency_manager}_{application_framework}".lower()`, `None -> ""`.
    pub fn registry_key(&self) -> String {
        [
            &self.language,
            &self.dependency_manager,
            &self.application_framework,
        ]
        .iter()
        .map(|v| v.as_deref().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("_")
        .to_lowercase()
    }
}

/// Python namedtuple repr, used inside upstream error messages.
impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let r = |v: &Option<String>| {
            v.as_ref()
                .map(|s| format!("'{s}'"))
                .unwrap_or_else(|| "None".into())
        };
        write!(
            f,
            "Capability(language={}, dependency_manager={}, application_framework={})",
            r(&self.language),
            r(&self.dependency_manager),
            r(&self.application_framework)
        )
    }
}

/// Upstream `BuildMode`.
pub mod build_mode {
    pub const DEBUG: &str = "debug";
    pub const RELEASE: &str = "release";
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildDirectory {
    Scratch,
    Artifacts,
    Source,
}

/// Upstream `BuildInSourceSupport`: which `build_in_source` values a workflow accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildInSourceSupport {
    NotSupported,
    OptionallySupported,
    ExclusivelySupported,
}

impl BuildInSourceSupport {
    pub fn values(self) -> &'static [bool] {
        match self {
            Self::NotSupported => &[false],
            Self::OptionallySupported => &[false, true],
            Self::ExclusivelySupported => &[true],
        }
    }
}

/// The arguments of upstream `LambdaBuilder.build(...)` (and `BaseWorkflow.__init__`).
#[derive(Debug, Clone)]
pub struct BuildParams {
    pub source_dir: PathBuf,
    pub artifacts_dir: PathBuf,
    pub scratch_dir: PathBuf,
    pub manifest_path: PathBuf,
    pub runtime: Option<String>,
    /// In-process only; not forwarded over JSON-RPC (as upstream).
    pub unpatched_runtime: Option<String>,
    pub optimizations: Option<Value>,
    pub options: Option<Map<String, Value>>,
    pub executable_search_paths: Option<Vec<PathBuf>>,
    pub mode: Option<String>,
    pub download_dependencies: bool,
    pub dependencies_dir: Option<PathBuf>,
    pub combine_dependencies: bool,
    /// Kept as the wire string so an unknown value fails validation exactly as upstream.
    pub architecture: String,
    pub is_building_layer: bool,
    pub experimental_flags: Vec<String>,
    pub build_in_source: Option<bool>,
}

impl BuildParams {
    /// Upstream defaults for everything except the four required paths.
    pub fn new(
        source_dir: impl Into<PathBuf>,
        artifacts_dir: impl Into<PathBuf>,
        scratch_dir: impl Into<PathBuf>,
        manifest_path: impl Into<PathBuf>,
    ) -> Self {
        Self {
            source_dir: source_dir.into(),
            artifacts_dir: artifacts_dir.into(),
            scratch_dir: scratch_dir.into(),
            manifest_path: manifest_path.into(),
            runtime: None,
            unpatched_runtime: None,
            optimizations: None,
            options: None,
            executable_search_paths: None,
            mode: None,
            download_dependencies: true,
            dependencies_dir: None,
            combine_dependencies: true,
            architecture: Architecture::X86_64.as_str().to_string(),
            is_building_layer: false,
            experimental_flags: Vec::new(),
            build_in_source: None,
        }
    }

    pub fn arch(&self) -> Architecture {
        Architecture::parse(&self.architecture).unwrap_or_default()
    }

    pub fn option(&self, key: &str) -> Option<&Value> {
        self.options.as_ref().and_then(|o| o.get(key))
    }

    pub fn search_paths(&self) -> &[PathBuf] {
        self.executable_search_paths.as_deref().unwrap_or(&[])
    }

    pub fn runtime_str(&self) -> String {
        crate::error::py_opt(&self.runtime)
    }
}

/// Static facts about a workflow class (upstream class attributes).
#[derive(Debug, Clone, Copy)]
pub struct WorkflowInfo {
    pub name: &'static str,
    pub language: &'static str,
    pub dependency_manager: Option<&'static str>,
    pub application_framework: Option<&'static str>,
    pub build_in_source_support: BuildInSourceSupport,
    pub default_build_dir: BuildDirectory,
}

impl WorkflowInfo {
    pub fn capability(&self) -> Capability {
        Capability::new(
            self.language,
            self.dependency_manager,
            self.application_framework,
        )
    }

    /// `BaseWorkflow._select_build_dir`
    pub fn select_build_dir(&self, params: &BuildParams, build_in_source: Option<bool>) -> PathBuf {
        let supported = self.build_in_source_support.values();
        let should_build_in_source = match build_in_source {
            Some(v) if supported.contains(&v) => v,
            other => {
                let default = self.default_build_dir == BuildDirectory::Source;
                if let Some(v) = other {
                    warn!(
                        "Workflow {} does not support value \"{}\" for building in source. Using default value \"{}\".",
                        self.name,
                        py_bool(v),
                        py_bool(default)
                    );
                }
                default
            }
        };
        if should_build_in_source {
            return params.source_dir.clone();
        }
        match self.default_build_dir {
            BuildDirectory::Scratch => params.scratch_dir.clone(),
            BuildDirectory::Artifacts => params.artifacts_dir.clone(),
            BuildDirectory::Source => params.source_dir.clone(),
        }
    }
}

fn py_bool(v: bool) -> &'static str {
    if v {
        "True"
    } else {
        "False"
    }
}

/// Outcome of validating one candidate executable.
#[derive(Debug, Clone)]
pub enum ValidationError {
    /// `MisMatchRuntimeError`: try the next candidate.
    Mismatch(String),
    /// `RuntimeValidatorError` (unsupported runtime/architecture): reported once, fails the build.
    Runtime(String),
}

/// Upstream validator objects (`RuntimeValidator` and subclasses).
pub trait Validator: Send + Sync {
    fn validate(&self, runtime_path: &Path) -> Result<PathBuf, ValidationError>;
}

/// Upstream no-op `RuntimeValidator`: only checks runtime + architecture are supported.
#[derive(Debug, Clone)]
pub struct RuntimeValidator {
    pub runtime: Option<String>,
    pub architecture: String,
}

impl RuntimeValidator {
    pub fn check(&self) -> Result<(), ValidationError> {
        let rt = crate::error::py_opt(&self.runtime);
        let Some(archs) = self.runtime.as_deref().and_then(runtime_architectures) else {
            return Err(ValidationError::Runtime(
                LambdaBuilderError::UnsupportedRuntime { runtime: rt }.to_string(),
            ));
        };
        if !archs.iter().any(|a| a.as_str() == self.architecture) {
            return Err(ValidationError::Runtime(
                LambdaBuilderError::UnsupportedArchitecture {
                    runtime: rt,
                    architecture: self.architecture.clone(),
                }
                .to_string(),
            ));
        }
        Ok(())
    }
}

impl Validator for RuntimeValidator {
    fn validate(&self, runtime_path: &Path) -> Result<PathBuf, ValidationError> {
        self.check()?;
        Ok(runtime_path.to_path_buf())
    }
}

/// Upstream `PathResolver`: `which` for `[runtime, binary, *additional_binaries]`.
#[derive(Debug, Clone)]
pub struct PathResolver {
    pub binary: String,
    pub runtime: Option<String>,
    pub additional_binaries: Vec<String>,
    pub executable_search_paths: Vec<PathBuf>,
}

impl PathResolver {
    pub fn exec_paths(&self) -> Result<Vec<PathBuf>, String> {
        let mut out = Vec::new();
        let executables = self
            .runtime
            .iter()
            .chain(std::iter::once(&self.binary))
            .chain(self.additional_binaries.iter());
        for exe in executables {
            out.extend(which(exe, &self.executable_search_paths));
        }
        if out.is_empty() {
            return Err(format!(
                "Path resolution for runtime: {} of binary: {} was not successful",
                crate::error::py_opt(&self.runtime),
                self.binary
            ));
        }
        Ok(out)
    }
}

/// Upstream `BinaryPath`: one binary's resolver and validator.
pub struct BinaryChecker {
    pub resolver: PathResolver,
    pub validator: Box<dyn Validator>,
}

/// Binaries `run` resolved, by name (resolver `binary`).
pub type ResolvedBinaries = BTreeMap<String, PathBuf>;

/// One build workflow instance (upstream `BaseWorkflow` subclass instance).
pub trait Workflow: Send + Sync {
    fn info(&self) -> &WorkflowInfo;
    fn params(&self) -> &BuildParams;
    /// The binaries `run` must find before executing (upstream `get_resolvers` + `get_validators`).
    fn binaries(&self) -> Vec<BinaryChecker>;
    /// The ordered actions, decided at construction time.
    fn actions(&self) -> &[Box<dyn Action>];
    /// Candidate paths for one binary, or the resolver's `ValueError` text. Override for a
    /// workflow whose upstream resolver is its own class (gradle, maven, dotnet).
    fn exec_paths(&self, binary: &BinaryChecker) -> Result<Vec<PathBuf>, String> {
        binary.resolver.exec_paths()
    }
}

/// Upstream default `get_resolvers` + `get_validators`.
pub fn default_binaries(info: &WorkflowInfo, params: &BuildParams) -> Vec<BinaryChecker> {
    vec![BinaryChecker {
        resolver: PathResolver {
            binary: info.language.to_string(),
            runtime: params.runtime.clone(),
            additional_binaries: vec![],
            executable_search_paths: params.search_paths().to_vec(),
        },
        validator: Box::new(RuntimeValidator {
            runtime: params.runtime.clone(),
            architecture: params.architecture.clone(),
        }),
    }]
}

/// Upstream `sanitize`: resolve and validate every binary, aggregating upstream's error messages.
pub fn resolve_binaries(
    name: &str,
    runtime: &Option<String>,
    binaries: &[BinaryChecker],
) -> Result<ResolvedBinaries, LambdaBuilderError> {
    resolve_binaries_with(name, runtime, binaries, &|b| b.resolver.exec_paths())
}

/// [`resolve_binaries`] with the candidate paths of each binary taken from `exec_paths`.
pub fn resolve_binaries_with(
    name: &str,
    runtime: &Option<String>,
    binaries: &[BinaryChecker],
    exec_paths: &dyn Fn(&BinaryChecker) -> Result<Vec<PathBuf>, String>,
) -> Result<ResolvedBinaries, LambdaBuilderError> {
    let mut valid = ResolvedBinaries::new();
    let mut invalid: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut errors: Vec<String> = Vec::new();
    for b in binaries {
        let key = b.resolver.binary.clone();
        invalid.insert(key.clone(), vec![]);
        let paths = exec_paths(b).map_err(|reason| LambdaBuilderError::WorkflowFailed {
            workflow_name: name.to_string(),
            action_name: "Resolver".into(),
            reason,
        })?;
        for p in paths {
            match b.validator.validate(&p) {
                Ok(v) => {
                    valid.insert(key.clone(), v);
                    break;
                }
                Err(ValidationError::Mismatch(m)) => {
                    debug!("Invalid executable for {key} at {}: {m}", p.display());
                    invalid
                        .get_mut(&key)
                        .expect("inserted")
                        .push(p.display().to_string());
                }
                Err(ValidationError::Runtime(m)) => {
                    debug!("Runtime validation error for {key}: {m}");
                    if !errors.contains(&m) {
                        errors.push(m);
                    }
                }
            }
        }
    }
    let fail = |reason: String| LambdaBuilderError::WorkflowFailed {
        workflow_name: name.to_string(),
        action_name: "Validation".into(),
        reason,
    };
    if !errors.is_empty() {
        return Err(fail(errors.join("\n")));
    }
    let names: std::collections::BTreeSet<&String> =
        binaries.iter().map(|b| &b.resolver.binary).collect();
    if names.len() != valid.len() {
        let rt = crate::error::py_opt(runtime);
        for n in names.into_iter().filter(|n| !valid.contains_key(*n)) {
            errors.push(format!(
                "Binary validation failed for {0}, searched for {0} in following locations  : {1} which did not satisfy constraints for runtime: {2}. Do you have {0} for runtime: {2} on your PATH?",
                n,
                py_list_repr(&invalid[n]),
                rt
            ));
        }
        return Err(fail(errors.join("\n")));
    }
    Ok(valid)
}

/// Upstream `BaseWorkflow.run` (with `@sanitize`).
pub fn run(workflow: &dyn Workflow) -> Result<ResolvedBinaries, LambdaBuilderError> {
    let info = workflow.info();
    let params = workflow.params();
    let resolved = resolve_binaries_with(info.name, &params.runtime, &workflow.binaries(), &|b| {
        workflow.exec_paths(b)
    })?;
    debug!("Running workflow '{}'", info.name);
    let actions = workflow.actions();
    if actions.is_empty() {
        return Err(LambdaBuilderError::WorkflowFailed {
            workflow_name: info.name.into(),
            action_name: "None".into(),
            reason: "Workflow does not have any actions registered".into(),
        });
    }
    let function_name = params
        .option("build_logical_id")
        .map(|v| {
            format!(
                "{}:",
                v.as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| v.to_string())
            )
        })
        .unwrap_or_default();
    for action in actions {
        let action_info = format!("{}:{}", info.name, action.name());
        info!("{function_name} Running {action_info}");
        match action.execute() {
            Ok(()) => debug!("{action_info} succeeded"),
            Err(ActionError::Failed(reason)) => {
                debug!("{action_info} failed");
                return Err(LambdaBuilderError::WorkflowFailed {
                    workflow_name: info.name.into(),
                    action_name: action.name().into(),
                    reason,
                });
            }
            Err(ActionError::Unknown(reason)) => {
                debug!("{action_info} raised unhandled exception");
                return Err(LambdaBuilderError::WorkflowUnknown {
                    workflow_name: info.name.into(),
                    action_name: action.name().into(),
                    reason,
                });
            }
        }
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::Purpose;

    static INFO: WorkflowInfo = WorkflowInfo {
        name: "TestWorkflow",
        language: "test-lang-that-does-not-exist",
        dependency_manager: Some("x"),
        application_framework: None,
        build_in_source_support: BuildInSourceSupport::OptionallySupported,
        default_build_dir: BuildDirectory::Artifacts,
    };

    struct Fails(bool);
    impl Action for Fails {
        fn name(&self) -> &'static str {
            "Act"
        }
        fn purpose(&self) -> Purpose {
            Purpose::CompileSource
        }
        fn execute(&self) -> Result<(), ActionError> {
            if self.0 {
                Err(ActionError::Failed("boom".into()))
            } else {
                Err(ActionError::Unknown("bang".into()))
            }
        }
    }

    struct Wf {
        params: BuildParams,
        actions: Vec<Box<dyn Action>>,
        binary: String,
    }
    impl Workflow for Wf {
        fn info(&self) -> &WorkflowInfo {
            &INFO
        }
        fn params(&self) -> &BuildParams {
            &self.params
        }
        fn binaries(&self) -> Vec<BinaryChecker> {
            let mut b = default_binaries(&INFO, &self.params);
            b[0].resolver.binary = self.binary.clone();
            b
        }
        fn actions(&self) -> &[Box<dyn Action>] {
            &self.actions
        }
    }

    fn params(runtime: &str) -> BuildParams {
        let mut p = BuildParams::new("/s", "/a", "/t", "/s/m");
        p.runtime = Some(runtime.into());
        p
    }

    #[test]
    fn registry_key_matches_upstream() {
        assert_eq!(
            Capability::new("provided", None, None).registry_key(),
            "provided__"
        );
        assert_eq!(
            Capability::new("Python", Some("PIP"), None).registry_key(),
            "python_pip_"
        );
    }

    #[test]
    fn select_build_dir_falls_back_to_default() {
        let p = params("nodejs20.x");
        assert_eq!(INFO.select_build_dir(&p, None), PathBuf::from("/a"));
        assert_eq!(INFO.select_build_dir(&p, Some(true)), PathBuf::from("/s"));
        let mut ns = INFO;
        ns.build_in_source_support = BuildInSourceSupport::NotSupported;
        ns.default_build_dir = BuildDirectory::Scratch;
        assert_eq!(ns.select_build_dir(&p, Some(true)), PathBuf::from("/t"));
    }

    #[test]
    fn resolver_failure_is_a_workflow_failure() {
        let wf = Wf {
            params: params("nodejs20.x"),
            actions: vec![],
            binary: "no-such-binary-xyz".into(),
        };
        let err = run(&wf).unwrap_err();
        assert_eq!(
            err.to_string(),
            "TestWorkflow:Resolver - Path resolution for runtime: nodejs20.x of binary: no-such-binary-xyz was not successful"
        );
    }

    #[test]
    fn unsupported_runtime_is_a_validation_failure() {
        let wf = Wf {
            params: params("cobol1"),
            actions: vec![],
            binary: "sh".into(),
        };
        assert_eq!(
            run(&wf).unwrap_err().to_string(),
            "TestWorkflow:Validation - Runtime cobol1 is not supported"
        );
    }

    #[test]
    fn empty_actions_and_action_errors_map_like_upstream() {
        let wf = Wf {
            params: params("nodejs20.x"),
            actions: vec![],
            binary: "sh".into(),
        };
        assert_eq!(
            run(&wf).unwrap_err().to_string(),
            "TestWorkflow:None - Workflow does not have any actions registered"
        );
        let wf = Wf {
            params: params("nodejs20.x"),
            actions: vec![Box::new(Fails(true))],
            binary: "sh".into(),
        };
        assert!(
            matches!(run(&wf).unwrap_err(), LambdaBuilderError::WorkflowFailed { reason, .. } if reason == "boom")
        );
        let wf = Wf {
            params: params("nodejs20.x"),
            actions: vec![Box::new(Fails(false))],
            binary: "sh".into(),
        };
        assert!(matches!(
            run(&wf).unwrap_err(),
            LambdaBuilderError::WorkflowUnknown { .. }
        ));
    }
}
