//! `JavaGradleWorkflow`. Upstream: `workflows/java_gradle/*`.
//!
//! `gradle build` runs in the source dir with upstream's init script, which moves every project's
//! `buildDir` under `<scratch>/<sha1(projectDir)>/build` and, after `build`, unpacks the project's
//! jar plus its runtime classpath into `build/distributions/lambda-build`; that tree is the artifact.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use sha1::{Digest, Sha1};

use crate::actions::{Action, CleanUpAction, Purpose};
use crate::error::{ActionError, LambdaBuilderError};
use crate::utils::{self, abspath};
use crate::workflow::{
    BinaryChecker, BuildDirectory, BuildInSourceSupport, BuildParams, PathResolver,
    RuntimeValidator, Workflow, WorkflowInfo,
};
use crate::workflows::java::{
    copytree_include, jar_file_filter, tool_exec_paths, JavaCopyDependenciesAction,
    JavaMoveDependenciesAction, JvmValidator,
};

pub static INFO: WorkflowInfo = WorkflowInfo {
    name: "JavaGradleWorkflow",
    language: "java",
    dependency_manager: Some("gradle"),
    application_framework: None,
    build_in_source_support: BuildInSourceSupport::NotSupported,
    default_build_dir: BuildDirectory::Scratch,
};

/// `resources/lambda-build-init.gradle`, verbatim.
pub const INIT_SCRIPT_CONTENT: &str = include_str!("resources/lambda-build-init.gradle");
pub const INIT_SCRIPT: &str = "lambda-build-init.gradle";
pub const SCRATCH_DIR_PROPERTY: &str = "software.amazon.aws.lambdabuilders.scratch-dir";
pub const GRADLE_CACHE_DIR_NAME: &str = "gradle-cache";

/// `GradleResolver.exec_paths`: the wrapper first, else `gradle`.
pub fn gradle_exec_paths(search_paths: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let wrapper = if cfg!(windows) {
        "gradlew.bat"
    } else {
        "gradlew"
    };
    tool_exec_paths(
        &[wrapper, "gradle"],
        search_paths,
        "No Gradle executable found!",
    )
}

/// `JavaGradleWorkflow._compute_scratch_subdir`: sha1 of `abspath(source_dir)`.
pub fn scratch_subdir(source_dir: &Path) -> String {
    let digest = Sha1::digest(abspath(source_dir).to_string_lossy().as_bytes());
    format!("{digest:x}")
}

/// `JavaGradleBuildAction` (+ `SubprocessGradle.build`).
#[derive(Debug, Clone)]
pub struct JavaGradleBuildAction {
    pub source_dir: PathBuf,
    pub build_file: PathBuf,
    pub scratch_dir: PathBuf,
    pub search_paths: Vec<PathBuf>,
}

impl JavaGradleBuildAction {
    pub fn gradle_cache_dir(&self) -> PathBuf {
        self.scratch_dir.join(GRADLE_CACHE_DIR_NAME)
    }

    /// The argv after the binary.
    pub fn args(&self, init_script: &Path) -> Vec<String> {
        vec![
            "build".into(),
            "--project-cache-dir".into(),
            self.gradle_cache_dir().display().to_string(),
            format!(
                "-D{SCRATCH_DIR_PROPERTY}={}",
                abspath(&self.scratch_dir).display()
            ),
            "--init-script".into(),
            init_script.display().to_string(),
        ]
    }
}

impl Action for JavaGradleBuildAction {
    fn name(&self) -> &'static str {
        "GradleBuild"
    }
    fn purpose(&self) -> Purpose {
        Purpose::CompileSource
    }
    fn description(&self) -> &'static str {
        "Building the project using Gradle"
    }
    fn execute(&self) -> Result<(), ActionError> {
        let init_script = self.scratch_dir.join(INIT_SCRIPT);
        fs::write(&init_script, INIT_SCRIPT_CONTENT)
            .map_err(|e| ActionError::Failed(utils::py_os_error(e, &init_script).to_string()))?;
        if !self.scratch_dir.exists() {
            fs::create_dir_all(&self.scratch_dir)?;
        }
        let failed = |m: String| ActionError::Failed(format!("Gradle Failed: {m}"));
        if !self.build_file.exists() {
            return Err(failed(format!(
                "Gradle build file not found: {}",
                self.build_file.display()
            )));
        }
        // `sanitize` already validated the first candidate, which is the one upstream runs.
        let gradle = gradle_exec_paths(&self.search_paths)
            .ok()
            .and_then(|p| p.into_iter().next())
            .unwrap_or_else(|| PathBuf::from("gradle"));
        let out = Command::new(&gradle)
            .args(self.args(&init_script))
            .current_dir(&self.source_dir)
            .output()?;
        if !out.status.success() {
            // shortcut: upstream decodes stderr as strict utf-8 (a bad byte is a WorkflowUnknown);
            // this decodes lossily.
            return Err(failed(
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            ));
        }
        Ok(())
    }
    fn describe(&self) -> String {
        format!(
            "{} ({})",
            self.source_dir.display(),
            self.build_file.display()
        )
    }
}

/// `JavaGradleCopyArtifactsAction` / `JavaGradleCopyLayerArtifactsAction` (`layer`).
#[derive(Debug, Clone)]
pub struct JavaGradleCopyArtifactsAction {
    pub artifacts_dir: PathBuf,
    pub build_dir: PathBuf,
    pub layer: bool,
}

impl Action for JavaGradleCopyArtifactsAction {
    fn name(&self) -> &'static str {
        if self.layer {
            "JavaGradleCopyLayerArtifacts"
        } else {
            "JavaGradleCopyArtifacts"
        }
    }
    fn purpose(&self) -> Purpose {
        Purpose::CopySource
    }
    fn description(&self) -> &'static str {
        "Copying the built artifacts"
    }
    fn execute(&self) -> Result<(), ActionError> {
        let build = self.build_dir.join("build");
        let lambda_build = build.join("distributions").join("lambda-build");
        let run = || -> std::io::Result<()> {
            if !self.artifacts_dir.exists() {
                fs::create_dir_all(&self.artifacts_dir)?;
            }
            if self.layer {
                let lib = self.artifacts_dir.join("lib");
                copytree_include(&build.join("libs"), &lib, &[], Some(jar_file_filter))?;
                copytree_include(&lambda_build.join("lib"), &lib, &[], Some(jar_file_filter))
            } else {
                utils::copytree(&lambda_build, &self.artifacts_dir, &[], false)
            }
        };
        run().map_err(|e| ActionError::Failed(e.to_string()))
    }
    fn describe(&self) -> String {
        format!(
            "{} -> {}",
            self.build_dir.display(),
            self.artifacts_dir.display()
        )
    }
}

pub struct JavaGradleWorkflow {
    params: BuildParams,
    actions: Vec<Box<dyn Action>>,
}

impl JavaGradleWorkflow {
    pub fn new(params: BuildParams) -> Result<Self, LambdaBuilderError> {
        // `BaseWorkflow.__init__` resolves the build dir for every workflow, warning when
        // the requested build-in-source value is unsupported (go, dotnet, rust: "False").
        INFO.select_build_dir(&params, params.build_in_source);
        let build_dir = params.scratch_dir.join(scratch_subdir(&params.source_dir));
        let mut actions: Vec<Box<dyn Action>> = vec![
            Box::new(JavaGradleBuildAction {
                source_dir: params.source_dir.clone(),
                build_file: params.manifest_path.clone(),
                scratch_dir: params.scratch_dir.clone(),
                search_paths: params.search_paths().to_vec(),
            }),
            Box::new(JavaGradleCopyArtifactsAction {
                artifacts_dir: params.artifacts_dir.clone(),
                build_dir,
                layer: params.is_building_layer,
            }),
        ];
        if let Some(deps) = &params.dependencies_dir {
            actions.push(Box::new(CleanUpAction {
                target_dir: deps.clone(),
            }));
            if params.combine_dependencies {
                actions.push(Box::new(JavaCopyDependenciesAction {
                    artifacts_dir: params.artifacts_dir.clone(),
                    dependencies_dir: deps.clone(),
                }));
            } else {
                actions.push(Box::new(JavaMoveDependenciesAction {
                    artifacts_dir: params.artifacts_dir.clone(),
                    dependencies_dir: deps.clone(),
                }));
            }
        }
        Ok(Self { params, actions })
    }

    pub fn boxed(params: BuildParams) -> Result<Box<dyn Workflow>, LambdaBuilderError> {
        Ok(Box::new(Self::new(params)?))
    }
}

impl Workflow for JavaGradleWorkflow {
    fn info(&self) -> &WorkflowInfo {
        &INFO
    }
    fn params(&self) -> &BuildParams {
        &self.params
    }
    fn binaries(&self) -> Vec<BinaryChecker> {
        vec![BinaryChecker {
            resolver: PathResolver {
                binary: "gradle".into(),
                runtime: None,
                additional_binaries: vec![],
                executable_search_paths: self.params.search_paths().to_vec(),
            },
            validator: Box::new(JvmValidator {
                base: RuntimeValidator {
                    runtime: self.params.runtime.clone(),
                    architecture: self.params.architecture.clone(),
                },
                line_prefixes: &["JVM", "Launcher JVM"],
                pattern: r"JVM:\s+([\d\.]+)",
                setting: "'targetCompatibility' in Gradle",
            }),
        }]
    }
    fn actions(&self) -> &[Box<dyn Action>] {
        &self.actions
    }
    fn exec_paths(&self, binary: &BinaryChecker) -> Result<Vec<PathBuf>, String> {
        gradle_exec_paths(&binary.resolver.executable_search_paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(t: &Path) -> BuildParams {
        let mut p = BuildParams::new(
            t.join("src"),
            t.join("a"),
            t.join("s"),
            t.join("src/build.gradle"),
        );
        p.runtime = Some("java21".into());
        p
    }

    fn names(wf: &JavaGradleWorkflow) -> Vec<&'static str> {
        wf.actions().iter().map(|a| a.name()).collect()
    }

    // Upstream tests/unit/workflows/java_gradle/test_workflow.py

    #[test]
    fn action_lists() {
        let t = tempfile::tempdir().unwrap();
        let mut p = params(t.path());
        assert_eq!(
            names(&JavaGradleWorkflow::new(p.clone()).unwrap()),
            vec!["GradleBuild", "JavaGradleCopyArtifacts"]
        );
        p.is_building_layer = true;
        p.dependencies_dir = Some(t.path().join("d"));
        assert_eq!(
            names(&JavaGradleWorkflow::new(p.clone()).unwrap()),
            vec![
                "GradleBuild",
                "JavaGradleCopyLayerArtifacts",
                "CleanUp",
                "JavaCopyDependencies"
            ]
        );
        p.combine_dependencies = false;
        assert_eq!(
            names(&JavaGradleWorkflow::new(p).unwrap())[3],
            "JavaMoveDependencies"
        );
    }

    #[test]
    fn scratch_subdir_is_sha1_of_abspath() {
        // python3 -c 'import hashlib;print(hashlib.sha1(b"/tmp/x").hexdigest())'
        assert_eq!(
            scratch_subdir(Path::new("/tmp/./x")),
            "e7ad2368a9224d8bdc303b4ac58430620eeb43f7"
        );
    }

    #[test]
    fn build_args_match_upstream() {
        let a = JavaGradleBuildAction {
            source_dir: "/src".into(),
            build_file: "/src/build.gradle".into(),
            scratch_dir: "/scratch".into(),
            search_paths: vec![],
        };
        assert_eq!(
            a.args(Path::new("/scratch/lambda-build-init.gradle")),
            vec![
                "build",
                "--project-cache-dir",
                "/scratch/gradle-cache",
                "-Dsoftware.amazon.aws.lambdabuilders.scratch-dir=/scratch",
                "--init-script",
                "/scratch/lambda-build-init.gradle"
            ]
        );
    }

    #[test]
    fn missing_build_file_fails_like_upstream() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir_all(t.path().join("s")).unwrap();
        let a = JavaGradleBuildAction {
            source_dir: t.path().into(),
            build_file: t.path().join("nope.gradle"),
            scratch_dir: t.path().join("s"),
            search_paths: vec![],
        };
        assert_eq!(
            a.execute().unwrap_err(),
            ActionError::Failed(format!(
                "Gradle Failed: Gradle build file not found: {}",
                t.path().join("nope.gradle").display()
            ))
        );
    }

    #[test]
    fn wrapper_is_preferred_and_missing_tool_is_upstreams_message() {
        let t = tempfile::tempdir().unwrap();
        let w = t.path().join("gradlew");
        fs::write(&w, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&w, fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(gradle_exec_paths(&[t.path().into()]).unwrap()[0], w);
        assert_eq!(
            tool_exec_paths(&["no-such-tool-xyz"], &[], "No Gradle executable found!").unwrap_err(),
            "No Gradle executable found!"
        );
    }
}
