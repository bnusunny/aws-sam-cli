//! Port of `aws-lambda-builders`.
//!
//! A [`Workflow`] builds one function's code for one [`Capability`]
//! (language + dependency manager + optional framework). Workflows are looked up in a
//! registry by capability, exactly as upstream `aws_lambda_builders.registry` does.
//!
//! Upstream: `aws_lambda_builders/{builder,workflow,registry,actions}.py` and
//! `aws_lambda_builders/workflows/*`.

use std::path::PathBuf;

/// Identifies a workflow. Upstream `Capability(language, dependency_manager, application_framework)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Capability {
    pub language: &'static str,
    pub dependency_manager: Option<&'static str>,
    pub application_framework: Option<&'static str>,
}

const fn cap(language: &'static str, dependency_manager: Option<&'static str>) -> Capability {
    Capability {
        language,
        dependency_manager,
        application_framework: None,
    }
}

/// Every workflow upstream ships, in upstream's naming. Porting status is tracked in
/// `docs/PROGRESS.md`; none is implemented yet.
pub const UPSTREAM_CAPABILITIES: &[Capability] = &[
    cap("python", Some("pip")),
    cap("python", Some("uv")),
    cap("nodejs", Some("npm")),
    cap("nodejs", Some("npm-esbuild")),
    cap("ruby", Some("bundler")),
    cap("java", Some("gradle")),
    cap("java", Some("maven")),
    cap("dotnet", Some("cli-package")),
    cap("go", Some("modules")),
    cap("rust", Some("cargo")),
    cap("provided", None),
];

/// Inputs shared by every workflow (upstream `BaseWorkflow.__init__`).
#[derive(Debug, Clone)]
pub struct BuildRequest {
    pub source_dir: PathBuf,
    pub artifacts_dir: PathBuf,
    pub scratch_dir: PathBuf,
    pub manifest_path: PathBuf,
    pub runtime: String,
    pub architecture: Architecture,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Architecture {
    #[default]
    X86_64,
    Arm64,
}

#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    #[error("no workflow registered for {0:?}")]
    UnsupportedCapability(Capability),
    #[error("workflow failed: {0}")]
    WorkflowFailed(String),
}

/// One build workflow.
pub trait Workflow {
    fn capability(&self) -> Capability;
    fn run(&self, request: &BuildRequest) -> Result<(), BuildError>;
}

/// Find the workflow for a capability. Returns an error until workflows are ported.
pub fn find_workflow(capability: Capability) -> Result<Box<dyn Workflow>, BuildError> {
    Err(BuildError::UnsupportedCapability(capability))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_capabilities_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for c in UPSTREAM_CAPABILITIES {
            assert!(seen.insert(*c), "duplicate capability {c:?}");
        }
        assert_eq!(UPSTREAM_CAPABILITIES.len(), 11);
    }
}
