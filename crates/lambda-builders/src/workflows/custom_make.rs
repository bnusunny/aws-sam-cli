//! `custom_make` workflow (`CustomMakeBuilder`, capability `provided`). Upstream:
//! `workflows/custom_make/{workflow,actions,make,validator,utils}.py`.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

use serde_json::Value;
use tracing::{debug, info};

use crate::actions::{Action, CopySourceAction, Purpose};
use crate::error::{ActionError, LambdaBuilderError};
use crate::workflow::{
    BinaryChecker, BuildDirectory, BuildInSourceSupport, BuildParams, PathResolver,
    ValidationError, Validator, Workflow, WorkflowInfo,
};

pub static INFO: WorkflowInfo = WorkflowInfo {
    name: "CustomMakeBuilder",
    language: "provided",
    dependency_manager: None,
    application_framework: None,
    build_in_source_support: BuildInSourceSupport::OptionallySupported,
    default_build_dir: BuildDirectory::Scratch,
};

pub const EXCLUDED_FILES: &[&str] = &[".aws-sam", ".git"];

/// Spawn `cmd` with piped stdout/stderr, collect stderr on a thread (upstream's
/// `shutil.copyfileobj` thread) and hand every stdout line (with its newline) to `on_line`.
/// Returns the exit status, the stripped stdout lines concatenated (upstream's return value) and
/// the raw stderr.
pub(crate) fn run_streaming(
    cmd: &mut Command,
    mut on_line: impl FnMut(&[u8]),
) -> io::Result<(ExitStatus, String, Vec<u8>)> {
    let mut child = cmd
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut err_pipe = child.stderr.take().expect("piped stderr");
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = err_pipe.read_to_end(&mut buf);
        buf
    });
    let mut stdout = String::new();
    let mut reader = BufReader::new(child.stdout.take().expect("piped stdout"));
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        on_line(&line);
        stdout.push_str(String::from_utf8_lossy(&line).trim());
    }
    let status = child.wait()?;
    let stderr = err_thread.join().unwrap_or_default();
    Ok((status, stdout, stderr))
}

/// `CustomMakeRuntimeValidator`: accepts any path, without even checking the runtime.
#[derive(Debug, Clone)]
pub struct CustomMakeRuntimeValidator;

impl Validator for CustomMakeRuntimeValidator {
    fn validate(&self, runtime_path: &Path) -> Result<PathBuf, ValidationError> {
        Ok(runtime_path.to_path_buf())
    }
}

/// `SubProcessMake`
#[derive(Debug, Clone)]
pub struct SubProcessMake {
    pub make_exe: PathBuf,
}

impl Default for SubProcessMake {
    /// Upstream builds this in the workflow constructor from `binaries["make"].binary_path`,
    /// which `sanitize` only fills in later, at `run()`: it is always `None` there, so the
    /// executable is always the bare `make` (`make.exe` on Windows), looked up on `PATH`.
    fn default() -> Self {
        Self {
            make_exe: PathBuf::from(if cfg!(windows) { "make.exe" } else { "make" }),
        }
    }
}

impl SubProcessMake {
    /// `SubProcessMake.run`: stdout is echoed to our stderr as it arrives; a non-zero exit is
    /// `Make Failed: <stderr>`.
    pub fn run(
        &self,
        args: &[String],
        env: &[(String, String)],
        cwd: &Path,
    ) -> Result<String, ActionError> {
        debug!("executing Make: {:?} {:?}", self.make_exe, args);
        let mut cmd = Command::new(&self.make_exe);
        cmd.args(args).current_dir(cwd);
        cmd.envs(env.iter().map(|(k, v)| (k, v)));
        let (status, stdout, stderr) = run_streaming(&mut cmd, |line| {
            let mut e = io::stderr();
            let _ = e.write_all(line);
            let _ = e.flush();
        })
        // An OSError from Popen (no such cwd, no make) is not a MakeExecutionError upstream.
        .map_err(|e| {
            ActionError::Unknown(
                crate::utils::py_spawn_error(e, Path::new(&self.make_exe), Some(cwd)).to_string(),
            )
        })?;
        if !status.success() {
            return Err(ActionError::Failed(format!(
                "Make Failed: {}",
                String::from_utf8_lossy(&stderr).trim()
            )));
        }
        Ok(stdout)
    }
}

/// `CustomMakeAction` (`MakeBuild`): `make --makefile <manifest> build-<LogicalId>` with
/// `ARTIFACTS_DIR` in the environment.
pub struct CustomMakeAction {
    pub artifacts_dir: PathBuf,
    pub manifest_path: PathBuf,
    pub subprocess_make: SubProcessMake,
    pub build_logical_id: String,
    pub working_directory: PathBuf,
}

impl CustomMakeAction {
    /// `artifact_dir_path`: on Windows, a POSIX-style path when `sh` is available.
    fn artifact_dir_path(&self) -> String {
        let s = self.artifacts_dir.display().to_string();
        if cfg!(windows) && !crate::utils::which("sh", &[]).is_empty() {
            return s.replace('\\', "/");
        }
        s
    }
}

impl Action for CustomMakeAction {
    fn name(&self) -> &'static str {
        "MakeBuild"
    }
    fn purpose(&self) -> Purpose {
        Purpose::CompileSource
    }
    fn description(&self) -> &'static str {
        "Running build target on Makefile"
    }
    fn execute(&self) -> Result<(), ActionError> {
        if !self.manifest_path.exists() {
            return Err(ActionError::Failed(format!(
                "Makefile not found at {}",
                self.manifest_path.display()
            )));
        }
        if !self.artifacts_dir.exists() {
            std::fs::create_dir_all(&self.artifacts_dir)?;
        }
        let artifacts = self.artifact_dir_path();
        info!(
            "{}: Current Artifacts Directory : {}",
            self.build_logical_id, artifacts
        );
        self.subprocess_make.run(
            &[
                "--makefile".to_string(),
                self.manifest_path.display().to_string(),
                format!("build-{}", self.build_logical_id),
            ],
            &[("ARTIFACTS_DIR".to_string(), artifacts)],
            &self.working_directory,
        )?;
        Ok(())
    }
    fn describe(&self) -> String {
        format!(
            "{} build-{} in {} -> {}",
            self.manifest_path.display(),
            self.build_logical_id,
            self.working_directory.display(),
            self.artifacts_dir.display()
        )
    }
}

/// `CustomMakeWorkflow`
pub struct CustomMakeWorkflow {
    params: BuildParams,
    actions: Vec<Box<dyn Action>>,
}

/// Python's `str()` of an option value, for upstream's messages.
fn py_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.into(),
        Some(other) => other.to_string(),
    }
}

/// Python truthiness of a JSON value.
pub(crate) fn py_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

impl CustomMakeWorkflow {
    pub fn new(params: BuildParams) -> Result<Self, LambdaBuilderError> {
        let build_dir = INFO.select_build_dir(&params, params.build_in_source);
        let logical_id = params.option("build_logical_id");
        if !py_truthy(logical_id) {
            return Err(LambdaBuilderError::WorkflowFailed {
                workflow_name: INFO.name.into(),
                action_name: "None".into(),
                reason: format!("Build target {} is not found!", py_str(logical_id)),
            });
        }
        let build_logical_id = py_str(logical_id);
        let working_directory = match params.option("working_directory") {
            v if py_truthy(v) => PathBuf::from(py_str(v)),
            _ => build_dir.clone(),
        };
        let mut actions: Vec<Box<dyn Action>> = Vec::new();
        if build_dir != params.source_dir {
            actions.push(Box::new(CopySourceAction::new(
                &params.source_dir,
                &build_dir,
                EXCLUDED_FILES,
            )));
        }
        actions.push(Box::new(CustomMakeAction {
            artifacts_dir: params.artifacts_dir.clone(),
            manifest_path: params.manifest_path.clone(),
            subprocess_make: SubProcessMake::default(),
            build_logical_id,
            working_directory,
        }));
        Ok(Self { params, actions })
    }

    pub fn boxed(params: BuildParams) -> Result<Box<dyn Workflow>, LambdaBuilderError> {
        Ok(Box::new(Self::new(params)?))
    }
}

impl Workflow for CustomMakeWorkflow {
    fn info(&self) -> &WorkflowInfo {
        &INFO
    }
    fn params(&self) -> &BuildParams {
        &self.params
    }
    /// `make` with runtime `provided` (a fixed string, not the build's runtime) on the search paths.
    fn binaries(&self) -> Vec<BinaryChecker> {
        vec![BinaryChecker {
            resolver: PathResolver {
                binary: "make".into(),
                runtime: Some("provided".into()),
                additional_binaries: vec![],
                executable_search_paths: self.params.search_paths().to_vec(),
            },
            validator: Box::new(CustomMakeRuntimeValidator),
        }]
    }
    fn actions(&self) -> &[Box<dyn Action>] {
        &self.actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn params(options: Value) -> BuildParams {
        let mut p = BuildParams::new("/src", "/art", "/scratch", "/src/Makefile");
        p.runtime = Some("provided".into());
        p.options = options.as_object().cloned();
        p
    }

    #[test]
    fn copies_to_scratch_then_runs_make_there() {
        let wf = CustomMakeWorkflow::new(params(json!({"build_logical_id": "Fn"}))).unwrap();
        let names: Vec<_> = wf.actions().iter().map(|a| a.name()).collect();
        assert_eq!(names, ["CopySource", "MakeBuild"]);
        assert_eq!(
            format!("{:?}", wf.actions()[1]),
            "MakeBuild(/src/Makefile build-Fn in /scratch -> /art)"
        );
    }

    #[test]
    fn in_source_and_working_directory() {
        let mut p = params(json!({"build_logical_id": "Fn", "working_directory": "/wd"}));
        p.build_in_source = Some(true);
        let wf = CustomMakeWorkflow::new(p).unwrap();
        assert_eq!(wf.actions().len(), 1);
        assert_eq!(
            format!("{:?}", wf.actions()[0]),
            "MakeBuild(/src/Makefile build-Fn in /wd -> /art)"
        );
    }

    #[test]
    fn missing_logical_id_fails_at_construction() {
        for (opts, shown) in [(json!({}), "None"), (json!({"build_logical_id": ""}), "")] {
            let err = CustomMakeWorkflow::new(params(opts)).err().unwrap();
            assert_eq!(
                err.to_string(),
                format!("CustomMakeBuilder:None - Build target {shown} is not found!")
            );
        }
    }

    #[test]
    fn runs_make_with_artifacts_dir() {
        if crate::utils::which("make", &[]).is_empty() {
            crate::skip("make not on PATH");
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let mk = d.path().join("Makefile");
        std::fs::write(
            &mk,
            "build-Fn:\n\techo hi > $(ARTIFACTS_DIR)/out\nbuild-Bad:\n\t@echo oops >&2; exit 3\n",
        )
        .unwrap();
        let art = d.path().join("a/b");
        let action = |id: &str| CustomMakeAction {
            artifacts_dir: art.clone(),
            manifest_path: mk.clone(),
            subprocess_make: SubProcessMake::default(),
            build_logical_id: id.into(),
            working_directory: d.path().to_path_buf(),
        };
        action("Fn").execute().unwrap();
        assert_eq!(std::fs::read_to_string(art.join("out")).unwrap(), "hi\n");
        // make adds its own `make: *** [...] Error 3` line to stderr.
        let ActionError::Failed(m) = action("Bad").execute().unwrap_err() else {
            panic!("expected ActionFailed")
        };
        assert!(m.starts_with("Make Failed: oops\n"), "{m}");
        let mut missing = action("Fn");
        missing.manifest_path = d.path().join("nope");
        assert_eq!(
            missing.execute().unwrap_err(),
            ActionError::Failed(format!(
                "Makefile not found at {}",
                d.path().join("nope").display()
            ))
        );
    }
}
