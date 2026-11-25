//! `JavaMavenWorkflow`. Upstream: `workflows/java_maven/*`.
//!
//! The source is copied to scratch, built there with `mvn clean install`, its runtime-scope
//! dependencies copied with `mvn dependency:copy-dependencies`, and `target/classes` (+
//! `target/dependency` as `lib/`) become the artifact.

use std::path::PathBuf;
use std::process::Command;

use tracing::debug;

use crate::actions::{Action, CleanUpAction, CopySourceAction, Purpose};
use crate::error::{ActionError, LambdaBuilderError};
use crate::utils;
use crate::workflow::{
    BinaryChecker, BuildDirectory, BuildInSourceSupport, BuildParams, PathResolver,
    RuntimeValidator, Workflow, WorkflowInfo,
};
use crate::workflows::java::{
    copytree_include, jar_file_filter, tool_exec_paths, JavaCopyDependenciesAction,
    JavaMoveDependenciesAction, JvmValidator,
};

pub static INFO: WorkflowInfo = WorkflowInfo {
    name: "JavaMavenWorkflow",
    language: "java",
    dependency_manager: Some("maven"),
    application_framework: None,
    build_in_source_support: BuildInSourceSupport::NotSupported,
    default_build_dir: BuildDirectory::Scratch,
};

pub const EXCLUDED_FILES: &[&str] = &[".aws-sam", ".git"];

/// `MavenResolver.exec_paths`
pub fn maven_exec_paths(search_paths: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    tool_exec_paths(&["mvn"], search_paths, "No Maven executable found!")
}

/// `SubprocessMaven`: runs the first resolved `mvn` (the one `sanitize` validated) in scratch.
#[derive(Debug, Clone)]
pub struct SubprocessMaven {
    pub search_paths: Vec<PathBuf>,
}

impl SubprocessMaven {
    pub const BUILD_ARGS: &'static [&'static str] = &["clean", "install"];
    pub const COPY_DEPENDENCY_ARGS: &'static [&'static str] = &[
        "dependency:copy-dependencies",
        "-DincludeScope=runtime",
        "-Dmdep.prependGroupId=true",
    ];

    fn run(&self, args: &[&str], cwd: &std::path::Path) -> Result<(), ActionError> {
        let mvn = maven_exec_paths(&self.search_paths)
            .ok()
            .and_then(|p| p.into_iter().next())
            .unwrap_or_else(|| PathBuf::from("mvn"));
        let out = Command::new(mvn).args(args).current_dir(cwd).output()?;
        debug!("Maven logs: {}", decode(&out.stdout));
        if !out.status.success() {
            return Err(ActionError::Failed(format!(
                "Maven Failed: {}",
                decode(&out.stderr)
            )));
        }
        Ok(())
    }
}

/// `utils.decode` with a UTF-8 locale: lossy, stripped.
fn decode(b: &[u8]) -> String {
    String::from_utf8_lossy(b).trim().to_string()
}

/// `JavaMavenBuildAction` (`build`) and `JavaMavenCopyDependencyAction` (`!build`).
#[derive(Debug, Clone)]
pub struct JavaMavenRunAction {
    pub scratch_dir: PathBuf,
    pub maven: SubprocessMaven,
    pub build: bool,
}

impl Action for JavaMavenRunAction {
    fn name(&self) -> &'static str {
        if self.build {
            "MavenBuild"
        } else {
            "MavenCopyDependency"
        }
    }
    fn purpose(&self) -> Purpose {
        if self.build {
            Purpose::CompileSource
        } else {
            Purpose::CopySource
        }
    }
    fn description(&self) -> &'static str {
        if self.build {
            "Building the project using Maven"
        } else {
            "Copy dependency jars to target directory"
        }
    }
    fn execute(&self) -> Result<(), ActionError> {
        let args = if self.build {
            SubprocessMaven::BUILD_ARGS
        } else {
            debug!("Running copy_dependency with scope: runtime");
            SubprocessMaven::COPY_DEPENDENCY_ARGS
        };
        self.maven.run(args, &self.scratch_dir)
    }
    fn describe(&self) -> String {
        self.scratch_dir.display().to_string()
    }
}

/// `JavaMavenCopyArtifactsAction` / `JavaMavenCopyLayerArtifactsAction` (`layer`).
#[derive(Debug, Clone)]
pub struct JavaMavenCopyArtifactsAction {
    pub scratch_dir: PathBuf,
    pub artifacts_dir: PathBuf,
    pub layer: bool,
}

impl JavaMavenCopyArtifactsAction {
    pub const LAYER_IGNORED_FOLDERS: &'static [&'static str] = &[
        "classes",
        "dependency",
        "generated-sources",
        "maven-archiver",
        "maven-status",
    ];
}

impl Action for JavaMavenCopyArtifactsAction {
    fn name(&self) -> &'static str {
        if self.layer {
            "MavenCopyLayerArtifacts"
        } else {
            "MavenCopyArtifacts"
        }
    }
    fn purpose(&self) -> Purpose {
        Purpose::CopySource
    }
    fn description(&self) -> &'static str {
        "Copying the built artifacts"
    }
    fn execute(&self) -> Result<(), ActionError> {
        let target = self.scratch_dir.join("target");
        let output = if self.layer {
            target.clone()
        } else {
            target.join("classes")
        };
        let dependency_output = target.join("dependency");
        if !output.exists() {
            return Err(ActionError::Failed(
                "Required target/classes directory was not produced from 'mvn package'".into(),
            ));
        }
        let lib = self.artifacts_dir.join("lib");
        let run = || -> std::io::Result<()> {
            if self.layer {
                let ignored: Vec<String> = Self::LAYER_IGNORED_FOLDERS
                    .iter()
                    .map(|s| s.to_string())
                    .collect();
                copytree_include(&output, &lib, &ignored, Some(jar_file_filter))?;
            } else {
                utils::copytree(&output, &self.artifacts_dir, &[], false)?;
            }
            if dependency_output.exists() {
                utils::copytree(&dependency_output, &lib, &[], false)?;
            }
            Ok(())
        };
        run().map_err(|e| ActionError::Failed(e.to_string()))
    }
    fn describe(&self) -> String {
        format!(
            "{} -> {}",
            self.scratch_dir.display(),
            self.artifacts_dir.display()
        )
    }
}

pub struct JavaMavenWorkflow {
    params: BuildParams,
    actions: Vec<Box<dyn Action>>,
}

impl JavaMavenWorkflow {
    pub fn new(params: BuildParams) -> Result<Self, LambdaBuilderError> {
        // `BaseWorkflow.__init__` resolves the build dir for every workflow, warning when
        // the requested build-in-source value is unsupported (go, dotnet, rust: "False").
        INFO.select_build_dir(&params, params.build_in_source);
        let maven = SubprocessMaven {
            search_paths: params.search_paths().to_vec(),
        };
        let scratch = params.scratch_dir.clone();
        let mut actions: Vec<Box<dyn Action>> = vec![
            Box::new(CopySourceAction::new(
                &params.source_dir,
                &scratch,
                EXCLUDED_FILES,
            )),
            Box::new(JavaMavenRunAction {
                scratch_dir: scratch.clone(),
                maven: maven.clone(),
                build: true,
            }),
            Box::new(JavaMavenRunAction {
                scratch_dir: scratch.clone(),
                maven,
                build: false,
            }),
            Box::new(JavaMavenCopyArtifactsAction {
                scratch_dir: scratch,
                artifacts_dir: params.artifacts_dir.clone(),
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

impl Workflow for JavaMavenWorkflow {
    fn info(&self) -> &WorkflowInfo {
        &INFO
    }
    fn params(&self) -> &BuildParams {
        &self.params
    }
    fn binaries(&self) -> Vec<BinaryChecker> {
        vec![BinaryChecker {
            resolver: PathResolver {
                binary: "mvn".into(),
                runtime: None,
                additional_binaries: vec![],
                executable_search_paths: self.params.search_paths().to_vec(),
            },
            validator: Box::new(JvmValidator {
                base: RuntimeValidator {
                    runtime: self.params.runtime.clone(),
                    architecture: self.params.architecture.clone(),
                },
                line_prefixes: &["Java version"],
                pattern: r"Java version:\s+([\d\.]+)",
                setting: "'maven.compiler.target' in Maven",
            }),
        }]
    }
    fn actions(&self) -> &[Box<dyn Action>] {
        &self.actions
    }
    fn exec_paths(&self, binary: &BinaryChecker) -> Result<Vec<PathBuf>, String> {
        maven_exec_paths(&binary.resolver.executable_search_paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;

    fn params(t: &Path) -> BuildParams {
        let mut p = BuildParams::new(
            t.join("src"),
            t.join("a"),
            t.join("s"),
            t.join("src/pom.xml"),
        );
        p.runtime = Some("java21".into());
        p
    }

    fn names(wf: &JavaMavenWorkflow) -> Vec<&'static str> {
        wf.actions().iter().map(|a| a.name()).collect()
    }

    // Upstream tests/unit/workflows/java_maven/test_workflow.py

    #[test]
    fn action_lists() {
        let t = tempfile::tempdir().unwrap();
        let mut p = params(t.path());
        assert_eq!(
            names(&JavaMavenWorkflow::new(p.clone()).unwrap()),
            vec![
                "CopySource",
                "MavenBuild",
                "MavenCopyDependency",
                "MavenCopyArtifacts"
            ]
        );
        p.is_building_layer = true;
        p.dependencies_dir = Some(t.path().join("d"));
        p.combine_dependencies = false;
        assert_eq!(
            names(&JavaMavenWorkflow::new(p).unwrap()),
            vec![
                "CopySource",
                "MavenBuild",
                "MavenCopyDependency",
                "MavenCopyLayerArtifacts",
                "CleanUp",
                "JavaMoveDependencies"
            ]
        );
    }

    #[test]
    fn missing_classes_is_upstreams_error() {
        let t = tempfile::tempdir().unwrap();
        let a = JavaMavenCopyArtifactsAction {
            scratch_dir: t.path().into(),
            artifacts_dir: t.path().join("a"),
            layer: false,
        };
        assert_eq!(
            a.execute().unwrap_err().to_string(),
            "Required target/classes directory was not produced from 'mvn package'"
        );
    }

    #[test]
    fn layer_copies_target_jars_and_dependencies_only() {
        let t = tempfile::tempdir().unwrap();
        let target = t.path().join("target");
        for d in ["classes", "dependency", "maven-status"] {
            fs::create_dir_all(target.join(d)).unwrap();
        }
        fs::write(target.join("layer-1.0.jar"), "j").unwrap();
        fs::write(target.join("classes/x.jar"), "x").unwrap();
        fs::write(target.join("dependency/dep.jar"), "d").unwrap();
        fs::write(target.join("dependency/readme.txt"), "r").unwrap();
        let a = JavaMavenCopyArtifactsAction {
            scratch_dir: t.path().into(),
            artifacts_dir: t.path().join("a"),
            layer: true,
        };
        a.execute().unwrap();
        let mut got: Vec<String> = utils::listdir(&t.path().join("a/lib")).unwrap();
        got.sort();
        assert_eq!(got, vec!["dep.jar", "layer-1.0.jar", "readme.txt"]);
    }
}
