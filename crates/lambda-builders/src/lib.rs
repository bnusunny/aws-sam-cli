//! Port of `aws-lambda-builders` 1.71.0.
//!
//! [`LambdaBuilder`] looks a workflow up by [`Capability`] in a static registry (upstream's
//! metaclass registry) and builds one function with it:
//!
//! ```no_run
//! use lambda_builders::{BuildParams, LambdaBuilder};
//! let builder = LambdaBuilder::new("python", Some("pip"), None)?;
//! let mut params = BuildParams::new("src", "out", "scratch", "src/requirements.txt");
//! params.runtime = Some("python3.12".into());
//! builder.build(params)?;
//! # Ok::<(), lambda_builders::LambdaBuilderError>(())
//! ```
//!
//! Out-of-process callers (SAM CLI `--use-container`) use the protocol-0.3 JSON-RPC types in [`rpc`].
//!
//! Upstream: `aws_lambda_builders/{builder,workflow,registry,actions,utils}.py`, `workflows/*`.

pub mod actions;
pub mod error;
pub mod rpc;
pub mod runtimes;
#[cfg(all(test, unix))]
mod test_support;
pub mod utils;
pub mod workflow;
pub mod workflows;
pub mod zipinfo;

use std::path::Path;

pub use error::{ActionError, LambdaBuilderError};
pub use runtimes::Architecture;
pub use workflow::{BuildParams, Capability, Workflow, WorkflowInfo};

/// `aws_lambda_builders.__version__` this crate ports.
pub const UPSTREAM_VERSION: &str = "1.71.0";
/// `aws_lambda_builders.RPC_PROTOCOL_VERSION`.
pub const RPC_PROTOCOL_VERSION: &str = "0.3";

type Constructor = fn(BuildParams) -> Result<Box<dyn Workflow>, LambdaBuilderError>;
type PrepareShared = fn(&Path, &[String]) -> Result<(), LambdaBuilderError>;

/// One registry entry: a workflow class.
pub struct WorkflowEntry {
    pub info: &'static WorkflowInfo,
    pub construct: Constructor,
    /// Upstream `BaseWorkflow.prepare_shared_project` override; `None` -> not supported.
    pub prepare_shared_project: Option<PrepareShared>,
}

/// Every workflow implemented so far, keyed by [`Capability::registry_key`].
pub static REGISTRY: &[WorkflowEntry] = &[
    WorkflowEntry {
        info: &workflows::python_pip::INFO,
        construct: workflows::python_pip::PythonPipWorkflow::boxed,
        prepare_shared_project: None,
    },
    WorkflowEntry {
        info: &workflows::python_uv::INFO,
        construct: workflows::python_uv::PythonUvWorkflow::boxed,
        prepare_shared_project: None,
    },
    WorkflowEntry {
        info: &workflows::nodejs_npm::INFO,
        construct: workflows::nodejs_npm::NodejsNpmWorkflow::boxed,
        prepare_shared_project: Some(workflows::nodejs_npm::prepare_shared_project),
    },
    WorkflowEntry {
        info: &workflows::nodejs_npm_esbuild::INFO,
        construct: workflows::nodejs_npm_esbuild::NodejsNpmEsbuildWorkflow::boxed,
        prepare_shared_project: Some(workflows::nodejs_npm::prepare_shared_project),
    },
    WorkflowEntry {
        info: &workflows::ruby_bundler::INFO,
        construct: workflows::ruby_bundler::RubyBundlerWorkflow::boxed,
        prepare_shared_project: None,
    },
    WorkflowEntry {
        info: &workflows::java_gradle::INFO,
        construct: workflows::java_gradle::JavaGradleWorkflow::boxed,
        prepare_shared_project: None,
    },
    WorkflowEntry {
        info: &workflows::java_maven::INFO,
        construct: workflows::java_maven::JavaMavenWorkflow::boxed,
        prepare_shared_project: None,
    },
    WorkflowEntry {
        info: &workflows::dotnet_clipackage::INFO,
        construct: workflows::dotnet_clipackage::DotnetCliPackageWorkflow::boxed,
        prepare_shared_project: None,
    },
    WorkflowEntry {
        info: &workflows::go_modules::INFO,
        construct: workflows::go_modules::GoModulesWorkflow::boxed,
        prepare_shared_project: None,
    },
    WorkflowEntry {
        info: &workflows::rust_cargo::INFO,
        construct: workflows::rust_cargo::RustCargoLambdaWorkflow::boxed,
        prepare_shared_project: None,
    },
    WorkflowEntry {
        info: &workflows::custom_make::INFO,
        construct: workflows::custom_make::CustomMakeWorkflow::boxed,
        prepare_shared_project: None,
    },
];

/// Every workflow upstream ships (`language`, `dependency_manager`); only some are in [`REGISTRY`].
pub const UPSTREAM_CAPABILITIES: &[(&str, Option<&str>)] = &[
    ("python", Some("pip")),
    ("python", Some("uv")),
    ("nodejs", Some("npm")),
    ("nodejs", Some("npm-esbuild")),
    ("ruby", Some("bundler")),
    ("java", Some("gradle")),
    ("java", Some("maven")),
    ("dotnet", Some("cli-package")),
    ("go", Some("modules")),
    ("rust", Some("cargo")),
    ("provided", None),
];

/// Upstream `registry.get_workflow`.
pub fn get_workflow(capability: &Capability) -> Result<&'static WorkflowEntry, LambdaBuilderError> {
    let key = capability.registry_key();
    REGISTRY
        .iter()
        .find(|e| e.info.capability().registry_key() == key)
        .ok_or_else(|| LambdaBuilderError::WorkflowNotFound {
            language: error::py_opt(&capability.language),
            dependency_manager: error::py_opt(&capability.dependency_manager),
            application_framework: error::py_opt(&capability.application_framework),
        })
}

/// Upstream `LambdaBuilder`: the library entry point.
pub struct LambdaBuilder {
    pub capability: Capability,
    entry: &'static WorkflowEntry,
}

impl LambdaBuilder {
    pub fn new(
        language: &str,
        dependency_manager: Option<&str>,
        application_framework: Option<&str>,
    ) -> Result<Self, LambdaBuilderError> {
        Self::from_capability(Capability::new(
            language,
            dependency_manager,
            application_framework,
        ))
    }

    pub fn from_capability(capability: Capability) -> Result<Self, LambdaBuilderError> {
        let entry = get_workflow(&capability)?;
        tracing::debug!(
            "Found workflow '{}' to support capabilities '{}'",
            entry.info.name,
            capability
        );
        Ok(Self { capability, entry })
    }

    pub fn workflow_name(&self) -> &'static str {
        self.entry.info.name
    }

    /// Construct the workflow without running it (for inspecting its action list).
    pub fn workflow(&self, params: BuildParams) -> Result<Box<dyn Workflow>, LambdaBuilderError> {
        (self.entry.construct)(params)
    }

    /// Upstream `LambdaBuilder.build`: create `scratch_dir`, construct the workflow, run it.
    pub fn build(&self, params: BuildParams) -> Result<(), LambdaBuilderError> {
        if !params.scratch_dir.exists() {
            std::fs::create_dir_all(&params.scratch_dir)
                .map_err(|e| LambdaBuilderError::Other(e.to_string()))?;
        }
        let wf = self.workflow(params)?;
        workflow::run(wf.as_ref()).map(|_| ())
    }

    /// Upstream `LambdaBuilder.prepare_shared_project`.
    pub fn prepare_shared_project(
        &self,
        project_root: &Path,
        experimental_flags: &[String],
    ) -> Result<(), LambdaBuilderError> {
        match self.entry.prepare_shared_project {
            Some(f) => f(project_root, experimental_flags),
            None => Err(LambdaBuilderError::SharedProjectNotSupported {
                capabilities: self.entry.info.capability().to_string(),
            }),
        }
    }
}

#[cfg(test)]
/// A test's fixture or tool is missing: print SKIP for a dev run, fail the test when
/// `SAM_RS_STRICT=1` (`make check-strict`), so a missing tool cannot hide a regression.
pub(crate) fn skip(why: &str) {
    if std::env::var_os("SAM_RS_STRICT").is_some_and(|v| v == "1") {
        panic!("SAM_RS_STRICT=1 and {why}");
    }
    eprintln!("SKIP: {why}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_capabilities_are_unique_and_eleven() {
        let mut seen = std::collections::HashSet::new();
        for c in UPSTREAM_CAPABILITIES {
            assert!(seen.insert(*c), "duplicate capability {c:?}");
        }
        assert_eq!(UPSTREAM_CAPABILITIES.len(), 11);
    }

    #[test]
    fn registry_keys_are_unique_and_upstream() {
        let mut seen = std::collections::HashSet::new();
        for e in REGISTRY {
            assert!(seen.insert(e.info.capability().registry_key()));
            let c = e.info.capability();
            assert!(UPSTREAM_CAPABILITIES
                .iter()
                .any(|(l, d)| c.language.as_deref() == Some(*l)
                    && c.dependency_manager.as_deref() == *d));
        }
    }

    #[test]
    fn lookup_is_case_insensitive_and_reports_missing() {
        assert_eq!(
            LambdaBuilder::new("PYTHON", Some("pip"), None)
                .unwrap()
                .workflow_name(),
            "PythonPipBuilder"
        );
        let err = LambdaBuilder::new("cobol", None, None).err().unwrap();
        assert_eq!(
            err.to_string(),
            "Unable to find a workflow matching given capability: cobol, None, None"
        );
    }

    #[test]
    fn shared_project_unsupported_message() {
        let b = LambdaBuilder::new("python", Some("pip"), None).unwrap();
        assert_eq!(
            b.prepare_shared_project(Path::new("/x"), &[]).unwrap_err().to_string(),
            "Workflow for capability 'Capability(language='python', dependency_manager='pip', application_framework=None)' \
             does not support preparing a project root shared by several functions"
        );
    }
}
