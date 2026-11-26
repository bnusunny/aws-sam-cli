//! `go_modules` workflow (`GoModulesBuilder`). Upstream:
//! `workflows/go_modules/{workflow,actions,builder,validator}.py`.

use std::path::{Component, Path, PathBuf};
use std::process::Command;

use regex::Regex;
use serde_json::Value;
use tracing::debug;

use crate::actions::{Action, Purpose};
use crate::error::{ActionError, LambdaBuilderError};
use crate::runtimes::Architecture;
use crate::workflow::{
    build_mode, default_binaries, BinaryChecker, BuildDirectory, BuildInSourceSupport, BuildParams,
    RuntimeValidator, ValidationError, Validator, Workflow, WorkflowInfo,
};

use super::custom_make::py_truthy;

pub static INFO: WorkflowInfo = WorkflowInfo {
    name: "GoModulesBuilder",
    language: "go",
    dependency_manager: Some("modules"),
    application_framework: None,
    build_in_source_support: BuildInSourceSupport::ExclusivelySupported,
    default_build_dir: BuildDirectory::Source,
};

/// Python's `type(v).__name__` for a JSON value, for upstream's `TypeError` texts.
fn py_type_name(v: Option<&Value>) -> &'static str {
    match v {
        None | Some(Value::Null) => "NoneType",
        Some(Value::Bool(_)) => "bool",
        Some(Value::Number(n)) if n.is_f64() => "float",
        Some(Value::Number(_)) => "int",
        Some(Value::String(_)) => "str",
        Some(Value::Array(_)) => "list",
        Some(Value::Object(_)) => "dict",
    }
}

/// `GoRuntimeValidator`: the base runtime/architecture check, then `go version` must be >= 1.11.
#[derive(Debug, Clone)]
pub struct GoRuntimeValidator {
    pub base: RuntimeValidator,
}

impl GoRuntimeValidator {
    /// `get_go_versions`: the first `go<major>.<minor>` in the output, `(0, 0)` when none.
    pub fn get_go_versions(version_string: &str) -> (u32, u32) {
        let re = Regex::new(r"go(\d)\.(x|\d+)").expect("regex");
        re.captures(version_string)
            .map(|c| {
                // shortcut: upstream's `int("x")` raises ValueError (a crash); `go version` never
                // prints `go1.x`, so it is treated as minor 0 (too old) here.
                (c[1].parse().unwrap_or(0), c[2].parse().unwrap_or(0))
            })
            .unwrap_or((0, 0))
    }
}

impl Validator for GoRuntimeValidator {
    fn validate(&self, runtime_path: &Path) -> Result<PathBuf, ValidationError> {
        let path = self.base.validate(runtime_path)?;
        let out = Command::new(&path).arg("version").output();
        if let Some(o) = out.ok().filter(|o| o.status.success()) {
            let (major, minor) = Self::get_go_versions(&String::from_utf8_lossy(&o.stdout));
            let min_minor = if major == 1 { 11 } else { 0 };
            if major >= 1 && minor >= min_minor {
                return Ok(path);
            }
        }
        Err(ValidationError::Mismatch(
            LambdaBuilderError::MisMatchRuntime {
                language: "go".into(),
                required_runtime: crate::error::py_opt(&self.base.runtime),
                runtime_path: path.display().to_string(),
            }
            .to_string(),
        ))
    }
}

fn go_binaries(params: &BuildParams) -> Vec<BinaryChecker> {
    let mut b = default_binaries(&INFO, params);
    b[0].validator = Box::new(GoRuntimeValidator {
        base: RuntimeValidator {
            runtime: params.runtime.clone(),
            architecture: params.architecture.clone(),
        },
    });
    b
}

/// The path `sanitize` stores in `binaries[name].binary_path`: the first candidate the
/// validator accepts. `run` has already checked one exists.
pub(crate) fn resolved_binary(checker: &BinaryChecker) -> Option<PathBuf> {
    checker
        .resolver
        .exec_paths()
        .ok()?
        .into_iter()
        .find_map(|p| checker.validator.validate(&p).ok())
}

/// `pathlib.Path(a, b)` rendered with `str()`: joined, with `.` parts and repeated or trailing
/// separators dropped.
fn pathlib_join(a: &Path, b: &str) -> PathBuf {
    a.join(b)
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect()
}

/// `GoModulesBuildAction` (`Build`) running `GoModulesBuilder.build`.
pub struct GoModulesBuildAction {
    pub source_dir: PathBuf,
    pub output_path: PathBuf,
    pub handler: Option<String>,
    pub mode: Option<String>,
    pub goarch: &'static str,
    pub trim_go_path: bool,
    pub go: BinaryChecker,
}

impl GoModulesBuildAction {
    /// `go build [-trimpath] [-gcflags "all=-N -l"] -o <output> <package>` (argv after the binary).
    pub fn build_args(&self) -> Vec<String> {
        let mut cmd = vec!["build".to_string()];
        if self.trim_go_path {
            debug!("Trimpath requested: Setting go build configuration to -trimpath");
            cmd.push("-trimpath".into());
        }
        if self
            .mode
            .as_deref()
            .is_some_and(|m| m.to_lowercase() == build_mode::DEBUG)
        {
            debug!("Debug build requested: Setting configuration to Debug");
            cmd.extend(["-gcflags".into(), "all=-N -l".into()]);
        }
        cmd.extend([
            "-o".into(),
            self.output_path.display().to_string(),
            self.source_dir.display().to_string(),
        ]);
        cmd
    }

    fn go(&self, go: &Path, args: &[String]) -> Result<std::process::Output, ActionError> {
        Command::new(go)
            .args(args)
            .current_dir(&self.source_dir)
            .env("GOOS", "linux")
            .env("GOARCH", self.goarch)
            .output()
            .map_err(|e| {
                ActionError::Unknown(
                    crate::utils::py_spawn_error(e, go, Some(&self.source_dir)).to_string(),
                )
            })
    }
}

impl Action for GoModulesBuildAction {
    fn name(&self) -> &'static str {
        "Build"
    }
    fn purpose(&self) -> Purpose {
        Purpose::CompileSource
    }
    fn description(&self) -> &'static str {
        "Building Go package with Go Modules"
    }
    fn execute(&self) -> Result<(), ActionError> {
        let go = resolved_binary(&self.go)
            .ok_or_else(|| ActionError::Unknown("go binary was not resolved".into()))?;
        let mut args = self.build_args();
        let out = self.go(&go, &args)?;
        if out.status.success() {
            return Ok(());
        }
        debug!("{}", String::from_utf8_lossy(&out.stderr).trim());
        debug!("Go files not found. Attempting to build for Go files in a different directory");
        // `_attempt_to_build_from_handler`: the package is `<source>/<handler>`.
        let Some(handler) = &self.handler else {
            return Err(ActionError::Unknown(
                "argument should be a str or an os.PathLike object where __fspath__ returns a str, not 'NoneType'".into(),
            ));
        };
        let package = pathlib_join(&self.source_dir, handler);
        *args.last_mut().expect("package arg") = package.display().to_string();
        debug!(
            "Go files not found at CodeUri {} . Descending into sub-directories to find the handler: {}",
            self.source_dir.display(),
            package.display()
        );
        let out = self.go(&go, &args)?;
        if !out.status.success() {
            return Err(ActionError::Failed(format!(
                "Builder Failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(())
    }
    fn describe(&self) -> String {
        format!("{:?}", self.build_args())
    }
}

/// `GoModulesWorkflow`
pub struct GoModulesWorkflow {
    params: BuildParams,
    actions: Vec<Box<dyn Action>>,
}

impl GoModulesWorkflow {
    pub fn new(params: BuildParams) -> Result<Self, LambdaBuilderError> {
        // `BaseWorkflow.__init__` resolves the build dir for every workflow, warning when
        // the requested build-in-source value is unsupported (go, dotnet, rust: "False").
        INFO.select_build_dir(&params, params.build_in_source);
        let handler_v = params.option("artifact_executable_name");
        let handler = handler_v.and_then(Value::as_str).map(str::to_string);
        // For `provided` (exactly; not provided.al2*) the binary must be named `bootstrap`.
        let output_path = if params.runtime.as_deref() != Some("provided") {
            match &handler {
                Some(h) => params.artifacts_dir.join(h),
                // os.path.join(artifacts_dir, <not a str>) raises TypeError in the constructor
                // (Python 3.12 `genericpath._check_arg_types` wording).
                None => {
                    return Err(LambdaBuilderError::Other(format!(
                        "join() argument must be str, bytes, or os.PathLike object, not '{}'",
                        py_type_name(handler_v)
                    )))
                }
            }
        } else {
            params.artifacts_dir.join("bootstrap")
        };
        // `utils.get_goarch`
        let goarch = if params.architecture == Architecture::Arm64.as_str() {
            "arm64"
        } else {
            "amd64"
        };
        let action = GoModulesBuildAction {
            source_dir: params.source_dir.clone(),
            output_path,
            handler,
            mode: params.mode.clone(),
            goarch,
            trim_go_path: py_truthy(params.option("trim_go_path")),
            go: go_binaries(&params).remove(0),
        };
        Ok(Self {
            params,
            actions: vec![Box::new(action)],
        })
    }

    pub fn boxed(params: BuildParams) -> Result<Box<dyn Workflow>, LambdaBuilderError> {
        Ok(Box::new(Self::new(params)?))
    }
}

impl Workflow for GoModulesWorkflow {
    fn info(&self) -> &WorkflowInfo {
        &INFO
    }
    fn params(&self) -> &BuildParams {
        &self.params
    }
    fn binaries(&self) -> Vec<BinaryChecker> {
        go_binaries(&self.params)
    }
    fn actions(&self) -> &[Box<dyn Action>] {
        &self.actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn params(runtime: &str, options: Value) -> BuildParams {
        let mut p = BuildParams::new("/src", "/art", "/scratch", "/src/go.mod");
        p.runtime = Some(runtime.into());
        p.options = options.as_object().cloned();
        p
    }

    #[test]
    fn version_parsing() {
        assert_eq!(
            GoRuntimeValidator::get_go_versions("go version go1.25.14 linux/amd64"),
            (1, 25)
        );
        assert_eq!(GoRuntimeValidator::get_go_versions("nothing"), (0, 0));
        assert_eq!(
            GoRuntimeValidator::get_go_versions("go version go2.0"),
            (2, 0)
        );
    }

    #[test]
    fn argv_matches_upstream() {
        let wf = GoModulesWorkflow::new(params(
            "go1.x",
            json!({"artifact_executable_name": "main", "trim_go_path": true}),
        ))
        .unwrap();
        assert_eq!(
            format!("{:?}", wf.actions()[0]),
            r#"Build(["build", "-trimpath", "-o", "/art/main", "/src"])"#
        );
        let mut p = params("provided", json!({"artifact_executable_name": "main"}));
        p.mode = Some("DEBUG".into());
        p.architecture = "arm64".into();
        let wf = GoModulesWorkflow::new(p).unwrap();
        assert_eq!(
            format!("{:?}", wf.actions()[0]),
            r#"Build(["build", "-gcflags", "all=-N -l", "-o", "/art/bootstrap", "/src"])"#
        );
        // Only exactly `provided` renames to bootstrap.
        let wf = GoModulesWorkflow::new(params(
            "provided.al2023",
            json!({"artifact_executable_name": "main"}),
        ))
        .unwrap();
        assert!(format!("{:?}", wf.actions()[0]).contains("/art/main"));
    }

    #[test]
    fn missing_handler_crashes_like_upstream() {
        let err = GoModulesWorkflow::new(params("go1.x", json!({})))
            .err()
            .unwrap();
        assert_eq!(
            err.to_string(),
            "join() argument must be str, bytes, or os.PathLike object, not 'NoneType'"
        );
        assert!(!err.is_workflow_error());
        assert!(GoModulesWorkflow::new(params("provided", json!({}))).is_ok());
    }

    #[test]
    fn pathlib_join_normalises() {
        assert_eq!(
            pathlib_join(Path::new("/a/b/"), "./cmd//x/"),
            PathBuf::from("/a/b/cmd/x")
        );
    }
}
