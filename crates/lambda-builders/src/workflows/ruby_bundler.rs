//! `ruby_bundler` workflow (`RubyBundlerBuilder`). Upstream: `workflows/ruby_bundler/{workflow,actions,bundler}.py`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use tracing::{debug, info, warn};

use crate::actions::{
    Action, CleanUpAction, CopyDependenciesAction, CopySourceAction, DependencyManager, Purpose,
};
use crate::error::{ActionError, LambdaBuilderError};
use crate::workflow::{
    default_binaries, BinaryChecker, BuildDirectory, BuildInSourceSupport, BuildParams, Workflow,
    WorkflowInfo,
};

pub static INFO: WorkflowInfo = WorkflowInfo {
    name: "RubyBundlerBuilder",
    language: "ruby",
    dependency_manager: Some("bundler"),
    application_framework: None,
    build_in_source_support: BuildInSourceSupport::NotSupported,
    default_build_dir: BuildDirectory::Artifacts,
};

pub const EXCLUDED_FILES: &[&str] = &[".aws-sam", ".git"];

/// Bundler's `GemfileNotFound` exit code.
pub const GEMFILE_NOT_FOUND: i32 = 10;

/// `SubprocessBundler`: runs `bundle` (`bundle.bat` on Windows).
#[derive(Debug, Clone, Default)]
pub struct SubprocessBundler {
    pub bundler_exe: Option<PathBuf>,
}

impl SubprocessBundler {
    fn exe(&self) -> PathBuf {
        self.bundler_exe.clone().unwrap_or_else(|| {
            PathBuf::from(if cfg!(windows) {
                "bundle.bat"
            } else {
                "bundle"
            })
        })
    }

    /// Stdout (stripped) on success. A missing Gemfile (exit 10) is a warning, and the `.bundle`
    /// dir bundler made before failing is removed; any other failure is `Bundler Failed: <out/err>`.
    pub fn run(&self, args: &[&str], cwd: &Path) -> Result<String, ActionError> {
        if args.is_empty() {
            return Err(ActionError::Unknown("requires at least one arg".into()));
        }
        debug!("executing Bundler: {:?} {:?}", self.exe(), args);
        let out = Command::new(self.exe())
            .args(args)
            .current_dir(cwd)
            .output()
            .map_err(|e| {
                ActionError::Unknown(
                    crate::utils::py_spawn_error(e, &self.exe(), Some(cwd)).to_string(),
                )
            })?;
        let code = out.status.code().unwrap_or(-1);
        if code != 0 {
            if code == GEMFILE_NOT_FOUND {
                warn!("Gemfile not found. Continuing the build without dependencies.");
                let bundle_dir = cwd.join(".bundle");
                if bundle_dir.is_dir() {
                    fs::remove_dir_all(&bundle_dir)?;
                }
            } else {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let message = match (stdout.is_empty(), err.is_empty()) {
                    (false, false) => format!("{stdout}\n{err}"),
                    (false, true) => stdout,
                    _ => err,
                };
                return Err(ActionError::Failed(format!("Bundler Failed: {message}")));
            }
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

/// `RubyBundlerInstallAction` (`RubyBundle`) and `RubyBundlerVendorAction` (`RubyBundleDeployment`).
pub struct BundleAction {
    pub source_dir: PathBuf,
    /// `false`: `without development:test`; `true`: `deployment true`
    pub deployment: bool,
    pub bundler: Arc<SubprocessBundler>,
}

impl BundleAction {
    pub fn config_args(&self) -> [&'static str; 5] {
        if self.deployment {
            ["config", "set", "--local", "deployment", "true"]
        } else {
            ["config", "set", "--local", "without", "development:test"]
        }
    }
}

impl Action for BundleAction {
    fn name(&self) -> &'static str {
        if self.deployment {
            "RubyBundleDeployment"
        } else {
            "RubyBundle"
        }
    }
    fn purpose(&self) -> Purpose {
        Purpose::ResolveDependencies
    }
    fn execute(&self) -> Result<(), ActionError> {
        debug!("Running bundle install in {}", self.source_dir.display());
        self.bundler.run(&self.config_args(), &self.source_dir)?;
        self.bundler.run(&["install"], &self.source_dir)?;
        Ok(())
    }
    fn describe(&self) -> String {
        format!(
            "bundle {} && bundle install (cwd {})",
            self.config_args().join(" "),
            self.source_dir.display()
        )
    }
}

/// `RubyBundlerWorkflow`
pub struct RubyBundlerWorkflow {
    params: BuildParams,
    actions: Vec<Box<dyn Action>>,
}

impl RubyBundlerWorkflow {
    pub fn new(params: BuildParams) -> Result<Self, LambdaBuilderError> {
        Ok(Self::with_bundler(
            params,
            Arc::new(SubprocessBundler::default()),
        ))
    }

    pub fn boxed(params: BuildParams) -> Result<Box<dyn Workflow>, LambdaBuilderError> {
        Ok(Box::new(Self::new(params)?))
    }

    pub fn with_bundler(params: BuildParams, bundler: Arc<SubprocessBundler>) -> Self {
        // Only warns when build_in_source is requested (NOT_SUPPORTED).
        INFO.select_build_dir(&params, params.build_in_source);
        let p = &params;
        let mut actions: Vec<Box<dyn Action>> = vec![Box::new(CopySourceAction::new(
            &p.source_dir,
            &p.artifacts_dir,
            EXCLUDED_FILES,
        ))];
        if p.download_dependencies {
            for deployment in [false, true] {
                actions.push(Box::new(BundleAction {
                    source_dir: p.artifacts_dir.clone(),
                    deployment,
                    bundler: bundler.clone(),
                }));
            }
            if let Some(deps_dir) = &p.dependencies_dir {
                actions.push(Box::new(CleanUpAction {
                    target_dir: deps_dir.clone(),
                }));
                actions.push(Box::new(CopyDependenciesAction {
                    deps: DependencyManager {
                        source_dir: p.source_dir.clone(),
                        artifact_dir: p.artifacts_dir.clone(),
                        dest_dir: deps_dir.clone(),
                        manifest_dir: None,
                    },
                    maintain_symlinks: false,
                }));
            }
        } else if let Some(deps_dir) = &p.dependencies_dir {
            actions.push(Box::new(CopySourceAction::new(
                deps_dir,
                &p.artifacts_dir,
                &[],
            )));
        } else {
            info!("download_dependencies is False and dependencies_dir is None. Copying the source files into the artifacts directory. ");
        }
        Self { params, actions }
    }
}

impl Workflow for RubyBundlerWorkflow {
    fn info(&self) -> &WorkflowInfo {
        &INFO
    }
    fn params(&self) -> &BuildParams {
        &self.params
    }
    fn binaries(&self) -> Vec<BinaryChecker> {
        default_binaries(&INFO, &self.params)
    }
    fn actions(&self) -> &[Box<dyn Action>] {
        &self.actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(wf: &RubyBundlerWorkflow) -> Vec<&'static str> {
        wf.actions().iter().map(|a| a.name()).collect()
    }

    fn params() -> BuildParams {
        let mut p = BuildParams::new("/src", "/art", "/scratch", "/src/Gemfile");
        p.runtime = Some("ruby3.2".into());
        p
    }

    // tests/unit/workflows/ruby_bundler/test_workflow.py
    #[test]
    fn action_lists_match_upstream() {
        let b = Arc::new(SubprocessBundler::default());
        let wf = RubyBundlerWorkflow::with_bundler(params(), b.clone());
        assert_eq!(
            names(&wf),
            ["CopySource", "RubyBundle", "RubyBundleDeployment"]
        );

        let mut p = params();
        p.dependencies_dir = Some("/deps".into());
        let wf = RubyBundlerWorkflow::with_bundler(p.clone(), b.clone());
        assert_eq!(
            names(&wf),
            [
                "CopySource",
                "RubyBundle",
                "RubyBundleDeployment",
                "CleanUp",
                "CopyDependencies"
            ]
        );

        p.download_dependencies = false;
        let wf = RubyBundlerWorkflow::with_bundler(p.clone(), b.clone());
        assert_eq!(names(&wf), ["CopySource", "CopySource"]);
        assert_eq!(
            format!("{:?}", wf.actions()[1]),
            "CopySource(/deps -> /art)"
        );

        p.dependencies_dir = None;
        let wf = RubyBundlerWorkflow::with_bundler(p, b);
        assert_eq!(names(&wf), ["CopySource"]);
    }

    #[cfg(unix)]
    fn fake_bundle(dir: &Path, script: &str) -> Arc<SubprocessBundler> {
        use std::os::unix::fs::PermissionsExt;
        let exe = dir.join("bundle");
        fs::write(&exe, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        Arc::new(SubprocessBundler {
            bundler_exe: Some(exe),
        })
    }

    // tests/unit/workflows/ruby_bundler/test_bundler.py
    #[cfg(unix)]
    #[test]
    fn subprocess_bundler_maps_output_and_exit_codes() {
        let t = tempfile::tempdir().unwrap();
        let b = fake_bundle(
            t.path(),
            r#"echo "  some encoded text  "; echo "$*" > args"#,
        );
        assert_eq!(b.run(&["install"], t.path()).unwrap(), "some encoded text");
        assert_eq!(
            fs::read_to_string(t.path().join("args")).unwrap(),
            "install\n"
        );

        let b = fake_bundle(t.path(), "echo 'some error text'; exit 1");
        assert_eq!(
            b.run(&["install"], t.path()).unwrap_err(),
            ActionError::Failed("Bundler Failed: some error text".into())
        );
        let b = fake_bundle(t.path(), "echo 'some error text' >&2; exit 1");
        assert_eq!(
            b.run(&["install"], t.path()).unwrap_err().to_string(),
            "Bundler Failed: some error text"
        );
        let b = fake_bundle(t.path(), "echo out; echo err >&2; exit 1");
        assert_eq!(
            b.run(&["install"], t.path()).unwrap_err().to_string(),
            "Bundler Failed: out\nerr"
        );
        assert_eq!(
            b.run(&[], t.path()).unwrap_err().to_string(),
            "requires at least one arg"
        );
    }

    #[cfg(unix)]
    #[test]
    fn missing_gemfile_is_tolerated_and_bundle_dir_removed() {
        let t = tempfile::tempdir().unwrap();
        let b = fake_bundle(t.path(), "mkdir -p .bundle; exit 10");
        assert_eq!(b.run(&["install"], t.path()).unwrap(), "");
        assert!(!t.path().join(".bundle").exists());
    }
}
