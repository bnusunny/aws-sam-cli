//! `python_pip` workflow (`PythonPipBuilder`). Upstream: `workflows/python_pip/{workflow,actions,validator,utils}.py`.

pub mod packager;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Map, Value};
use tracing::{debug, info, warn};

use crate::actions::{Action, CleanUpAction, CopySourceAction, LinkSourceAction, Purpose};
use crate::error::{ActionError, LambdaBuilderError};
use crate::runtimes::Architecture;
use crate::workflow::{
    BinaryChecker, BuildDirectory, BuildInSourceSupport, BuildParams, PathResolver,
    RuntimeValidator, ValidationError, Validator, Workflow, WorkflowInfo,
};

use packager::{DependencyBuilder, PipRunner, SubprocessPip};

pub static INFO: WorkflowInfo = WorkflowInfo {
    name: "PythonPipBuilder",
    language: "python",
    dependency_manager: Some("pip"),
    application_framework: None,
    build_in_source_support: BuildInSourceSupport::NotSupported,
    default_build_dir: BuildDirectory::Scratch,
};

/// Common source files left out of the artifacts (trimmed Python.gitignore), verbatim.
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
    ".vscode",
    ".idea",
];

pub const PARENT_PYTHON_PKGS_KEY: &str = "parent_python_packages";
pub const EXPERIMENTAL_FLAG_BUILD_PERFORMANCE: &str = "experimentalBuildPerformance";

pub fn is_experimental_build_improvements_enabled(flags: &[String]) -> bool {
    flags
        .iter()
        .any(|f| f == EXPERIMENTAL_FLAG_BUILD_PERFORMANCE)
}

/// `PythonRuntimeValidator`: the candidate interpreter must be exactly the runtime's major.minor.
#[derive(Debug, Clone)]
pub struct PythonRuntimeValidator {
    pub base: RuntimeValidator,
}

impl Validator for PythonRuntimeValidator {
    fn validate(&self, runtime_path: &Path) -> Result<PathBuf, ValidationError> {
        let path = self.base.validate(runtime_path)?;
        let runtime = self.base.runtime.clone().unwrap_or_default();
        let ver = runtime.replace("python", "");
        let (major, minor) = ver.split_once('.').unwrap_or((&ver, ""));
        let script = format!("import sys; assert sys.version_info.major == {major} and sys.version_info.minor == {minor}");
        let ok = Command::new(&path)
            .args(["-c", &script])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok {
            Ok(path)
        } else {
            Err(ValidationError::Mismatch(
                LambdaBuilderError::MisMatchRuntime {
                    language: "python".into(),
                    required_runtime: runtime,
                    runtime_path: path.display().to_string(),
                }
                .to_string(),
            ))
        }
    }
}

fn python_resolver(params: &BuildParams) -> PathResolver {
    // `_get_additional_binaries`: python3 too when the runtime is 3.x.
    let major = params
        .runtime
        .as_deref()
        .map(|r| r.replace("python", ""))
        .and_then(|v| v.split('.').next().map(str::to_string));
    PathResolver {
        binary: "python".into(),
        runtime: params.runtime.clone(),
        additional_binaries: if major.as_deref() == Some("3") {
            vec!["python3".into()]
        } else {
            vec![]
        },
        executable_search_paths: params.search_paths().to_vec(),
    }
}

fn python_validator(params: &BuildParams) -> PythonRuntimeValidator {
    PythonRuntimeValidator {
        base: RuntimeValidator {
            runtime: params.runtime.clone(),
            architecture: params.architecture.clone(),
        },
    }
}

/// `PythonPipBuildAction` (`ResolveDependencies`): find a Python with pip, then build site-packages.
pub struct PythonPipBuildAction {
    pub artifacts_dir: PathBuf,
    pub scratch_dir: PathBuf,
    pub manifest_path: PathBuf,
    pub runtime: String,
    pub dependencies_dir: Option<PathBuf>,
    pub resolver: PathResolver,
    pub validator: PythonRuntimeValidator,
    pub architecture: Architecture,
}

impl PythonPipBuildAction {
    fn find_runtime_with_pip(&self) -> Result<(SubprocessPip, PathBuf), ActionError> {
        let paths = self.resolver.exec_paths().unwrap_or_default();
        for p in paths {
            match self.validator.validate(&p) {
                Ok(valid) => match SubprocessPip::new(&valid) {
                    Ok(pip) => return Ok((pip, valid)),
                    Err(_) => debug!("Python runtime path '{}' does not contain pip", p.display()),
                },
                Err(_) => debug!(
                    "Python runtime path '{}' does not match the workflow",
                    p.display()
                ),
            }
        }
        Err(ActionError::Failed(
            "Failed to find a Python runtime containing pip on the PATH.".into(),
        ))
    }
}

impl Action for PythonPipBuildAction {
    fn name(&self) -> &'static str {
        "ResolveDependencies"
    }
    fn purpose(&self) -> Purpose {
        Purpose::ResolveDependencies
    }
    fn description(&self) -> &'static str {
        "Installing dependencies from PIP"
    }
    fn execute(&self) -> Result<(), ActionError> {
        let (pip, python) = self.find_runtime_with_pip()?;
        let builder = DependencyBuilder {
            runtime: self.runtime.clone(),
            python_exe: python,
            pip: PipRunner { pip: &pip },
            architecture: self.architecture,
        };
        let target = self
            .dependencies_dir
            .as_ref()
            .unwrap_or(&self.artifacts_dir);
        builder
            .build_site_packages(&self.manifest_path, target, &self.scratch_dir)
            .map_err(|e| match e {
                // Upstream turns only `PackagerError` into ActionFailed; an OSError,
                // UnicodeDecodeError, BadZipFile or UnsupportedPackageError (a plain Exception
                // upstream) escapes as WorkflowUnknown.
                e @ packager::PackagerError::UnsupportedPackage(_) => {
                    ActionError::Unknown(e.to_string())
                }
                packager::PackagerError::Io(m) => ActionError::Unknown(m),
                e => ActionError::Failed(e.to_string()),
            })
    }
    fn describe(&self) -> String {
        format!(
            "{} -> {}",
            self.manifest_path.display(),
            self.dependencies_dir
                .as_ref()
                .unwrap_or(&self.artifacts_dir)
                .display()
        )
    }
}

/// `PythonCreateParentPackagesAction` (`CreateParentPackages`): nest the artifacts under
/// `options.parent_python_packages` (dotted path).
pub struct PythonCreateParentPackagesAction {
    pub source_dir: PathBuf,
    pub dest_dir: PathBuf,
    pub options: Option<Map<String, Value>>,
}

impl Action for PythonCreateParentPackagesAction {
    fn name(&self) -> &'static str {
        "CreateParentPackages"
    }
    fn purpose(&self) -> Purpose {
        Purpose::CopySource
    }
    fn description(&self) -> &'static str {
        "Creating parent Python packages"
    }
    fn execute(&self) -> Result<(), ActionError> {
        let parts: Vec<&str> = match self
            .options
            .as_ref()
            .and_then(|o| o.get(PARENT_PYTHON_PKGS_KEY))
            .and_then(Value::as_str)
        {
            Some(s) if !s.is_empty() => s.split('.').collect(),
            _ => return Ok(()),
        };
        let target = parts
            .iter()
            .fold(self.dest_dir.clone(), |p, part| p.join(part));
        if target.exists() {
            warn!(
                "Skipping creating package {} as it would overwrite existing folder",
                target.display()
            );
            return Ok(());
        }
        fs::create_dir_all(&target)?;
        let mut names = crate::utils::listdir_os(&self.source_dir)?;
        names.sort();
        for name in names {
            let at = self.dest_dir.join(&name);
            if at.exists() {
                fs::rename(&at, target.join(&name))?;
            } else {
                debug!(
                    "{} does not exist in the build path, skipping.",
                    self.source_dir.join(&name).display()
                );
            }
        }
        Ok(())
    }
}

/// `PythonPipWorkflow`
pub struct PythonPipWorkflow {
    params: BuildParams,
    use_pip: bool,
    actions: Vec<Box<dyn Action>>,
}

impl PythonPipWorkflow {
    pub fn new(params: BuildParams) -> Result<Self, LambdaBuilderError> {
        // `BaseWorkflow.__init__` resolves the build dir for every workflow, warning when
        // the requested build-in-source value is unsupported (go, dotnet, rust: "False").
        INFO.select_build_dir(&params, params.build_in_source);
        let mut actions: Vec<Box<dyn Action>> = Vec::new();
        let mut use_pip = false;
        if !params.download_dependencies && params.dependencies_dir.is_none() {
            info!("download_dependencies is False and dependencies_dir is None. Copying the source files into the artifacts directory. ");
        }
        let src =
            || CopySourceAction::new(&params.source_dir, &params.artifacts_dir, EXCLUDED_FILES);
        if !params.manifest_path.is_file() {
            warn!("requirements.txt file not found. Continuing the build without dependencies.");
            actions.push(Box::new(src()));
            return Ok(Self {
                params,
                use_pip,
                actions,
            });
        }
        if params.download_dependencies {
            use_pip = true;
            if let Some(d) = &params.dependencies_dir {
                actions.push(Box::new(CleanUpAction {
                    target_dir: d.clone(),
                }));
            }
            actions.push(Box::new(PythonPipBuildAction {
                artifacts_dir: params.artifacts_dir.clone(),
                scratch_dir: params.scratch_dir.clone(),
                manifest_path: params.manifest_path.clone(),
                runtime: params.runtime_str(),
                dependencies_dir: params.dependencies_dir.clone(),
                resolver: python_resolver(&params),
                validator: python_validator(&params),
                architecture: params.arch(),
            }));
        }
        let create_parents = params
            .options
            .as_ref()
            .is_some_and(|o| o.contains_key(PARENT_PYTHON_PKGS_KEY));
        if let (Some(d), true) = (&params.dependencies_dir, params.combine_dependencies) {
            // Link instead of copy only for layers (sam local mounts a function's build dir, where
            // links outside it break) and not when parent packages are created afterwards.
            if params.is_building_layer
                && !create_parents
                && is_experimental_build_improvements_enabled(&params.experimental_flags)
            {
                actions.push(Box::new(LinkSourceAction {
                    source_dir: d.clone(),
                    dest_dir: params.artifacts_dir.clone(),
                }));
            } else {
                actions.push(Box::new(CopySourceAction::new(
                    d,
                    &params.artifacts_dir,
                    &[],
                )));
            }
        }
        actions.push(Box::new(src()));
        if create_parents {
            actions.push(Box::new(PythonCreateParentPackagesAction {
                source_dir: params.source_dir.clone(),
                dest_dir: params.artifacts_dir.clone(),
                options: params.options.clone(),
            }));
        }
        Ok(Self {
            params,
            use_pip,
            actions,
        })
    }

    pub fn boxed(params: BuildParams) -> Result<Box<dyn Workflow>, LambdaBuilderError> {
        Ok(Box::new(Self::new(params)?))
    }
}

impl Workflow for PythonPipWorkflow {
    fn info(&self) -> &WorkflowInfo {
        &INFO
    }
    fn params(&self) -> &BuildParams {
        &self.params
    }
    fn binaries(&self) -> Vec<BinaryChecker> {
        let validator: Box<dyn Validator> = if self.use_pip {
            Box::new(python_validator(&self.params))
        } else {
            Box::new(RuntimeValidator {
                runtime: self.params.runtime.clone(),
                architecture: self.params.architecture.clone(),
            })
        };
        vec![BinaryChecker {
            resolver: python_resolver(&self.params),
            validator,
        }]
    }
    fn actions(&self) -> &[Box<dyn Action>] {
        &self.actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(wf: &PythonPipWorkflow) -> Vec<&'static str> {
        wf.actions().iter().map(|a| a.name()).collect()
    }

    fn params(t: &Path, with_manifest: bool) -> BuildParams {
        let m = t.join("requirements.txt");
        if with_manifest {
            fs::write(&m, "foo").unwrap();
        }
        let mut p = BuildParams::new(t, t.join("a"), t.join("s"), m);
        p.runtime = Some("python3.12".into());
        p
    }

    // Action lists from upstream tests/unit/workflows/python_pip/test_workflow.py.

    #[test]
    fn no_manifest_copies_source_only() {
        let t = tempfile::tempdir().unwrap();
        let wf = PythonPipWorkflow::new(params(t.path(), false)).unwrap();
        assert_eq!(names(&wf), vec!["CopySource"]);
        assert!(!wf.use_pip);
    }

    #[test]
    fn manifest_installs_then_copies() {
        let t = tempfile::tempdir().unwrap();
        let wf = PythonPipWorkflow::new(params(t.path(), true)).unwrap();
        assert_eq!(names(&wf), vec!["ResolveDependencies", "CopySource"]);
        assert!(wf.use_pip);
    }

    #[test]
    fn dependencies_dir_variants() {
        let t = tempfile::tempdir().unwrap();
        let mut p = params(t.path(), true);
        p.dependencies_dir = Some(t.path().join("deps"));
        assert_eq!(
            names(&PythonPipWorkflow::new(p.clone()).unwrap()),
            vec!["CleanUp", "ResolveDependencies", "CopySource", "CopySource"]
        );
        p.download_dependencies = false;
        assert_eq!(
            names(&PythonPipWorkflow::new(p.clone()).unwrap()),
            vec!["CopySource", "CopySource"]
        );
        p.combine_dependencies = false;
        assert_eq!(
            names(&PythonPipWorkflow::new(p.clone()).unwrap()),
            vec!["CopySource"]
        );
        p.combine_dependencies = true;
        p.download_dependencies = true;
        p.is_building_layer = true;
        p.experimental_flags = vec![EXPERIMENTAL_FLAG_BUILD_PERFORMANCE.into()];
        assert_eq!(
            names(&PythonPipWorkflow::new(p.clone()).unwrap()),
            vec!["CleanUp", "ResolveDependencies", "LinkSource", "CopySource"]
        );
        p.options = Some(serde_json::from_str(r#"{"parent_python_packages":"a.b"}"#).unwrap());
        assert_eq!(
            names(&PythonPipWorkflow::new(p).unwrap()),
            vec![
                "CleanUp",
                "ResolveDependencies",
                "CopySource",
                "CopySource",
                "CreateParentPackages"
            ]
        );
    }

    #[test]
    fn resolver_adds_python3_for_3x() {
        let t = tempfile::tempdir().unwrap();
        let r = python_resolver(&params(t.path(), false));
        assert_eq!(r.additional_binaries, vec!["python3".to_string()]);
        assert_eq!(r.runtime.as_deref(), Some("python3.12"));
    }

    #[test]
    fn parent_packages_nest_source_entries() {
        let t = tempfile::tempdir().unwrap();
        let (src, dst) = (t.path().join("src"), t.path().join("dst"));
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(src.join("app.py"), "").unwrap();
        fs::write(dst.join("app.py"), "").unwrap();
        fs::create_dir(dst.join("dep")).unwrap();
        PythonCreateParentPackagesAction {
            source_dir: src,
            dest_dir: dst.clone(),
            options: Some(serde_json::from_str(r#"{"parent_python_packages":"a.b"}"#).unwrap()),
        }
        .execute()
        .unwrap();
        assert!(dst.join("a/b/app.py").is_file());
        assert!(dst.join("dep").is_dir(), "dependencies stay at the root");
    }
}
