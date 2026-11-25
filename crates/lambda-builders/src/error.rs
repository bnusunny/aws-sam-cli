//! Public errors. Upstream: `aws_lambda_builders/exceptions.py` (all subclass `LambdaBuilderError`),
//! plus the workflow-specific `MissingPipError` and `NpmExecutionError`.
//!
//! Display strings are upstream's `MESSAGE` templates verbatim, because SAM CLI and its users match
//! on them. Python renders a missing value as `None`; [`py_opt`] does the same.

/// Render an optional value the way Python's `str.format` renders `None`.
pub fn py_opt(v: &Option<String>) -> String {
    v.clone().unwrap_or_else(|| "None".to_string())
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LambdaBuilderError {
    #[error("A builder for the given capabilities '{capabilities}' was not found")]
    UnsupportedManifest { capabilities: String },

    #[error(
        "{language} executable found in your path does not match runtime. \n Expected version: {required_runtime}, Found a different version at {runtime_path}. \n Possibly related: https://github.com/awslabs/aws-lambda-builders/issues/30"
    )]
    MisMatchRuntime {
        language: String,
        required_runtime: String,
        runtime_path: String,
    },

    #[error("Runtime validation error for {runtime}")]
    RuntimeValidator { runtime: String },

    #[error("Runtime {runtime} is not supported")]
    UnsupportedRuntime { runtime: String },

    #[error("Architecture {architecture} is not supported for runtime {runtime}")]
    UnsupportedArchitecture {
        runtime: String,
        architecture: String,
    },

    #[error("Unable to find a workflow matching given capability: {language}, {dependency_manager}, {application_framework}")]
    WorkflowNotFound {
        language: String,
        dependency_manager: String,
        application_framework: String,
    },

    #[error("{workflow_name}:{action_name} - {reason}")]
    WorkflowFailed {
        workflow_name: String,
        action_name: String,
        reason: String,
    },

    #[error("{workflow_name}:{action_name} - {reason}")]
    WorkflowUnknown {
        workflow_name: String,
        action_name: String,
        reason: String,
    },

    #[error("Workflow for capability '{capabilities}' does not support preparing a project root shared by several functions")]
    SharedProjectNotSupported { capabilities: String },

    #[error("Preparing the shared project root {project_root} failed: {reason}")]
    SharedProjectPreparation {
        project_root: String,
        reason: String,
    },

    /// `python_pip.exceptions.MissingPipError`
    #[error("pip executable not found in your python environment at {python_path}")]
    MissingPip { python_path: String },

    /// `nodejs_npm.exceptions.NpmExecutionError`
    #[error("NPM Failed: {message}")]
    NpmExecution { message: String },

    /// Anything upstream would surface as an un-typed Python exception (a crash, JSON-RPC code 500).
    #[error("{0}")]
    Other(String),
}

impl LambdaBuilderError {
    /// `WorkflowNotFoundError`, `WorkflowFailedError` and `WorkflowUnknownError` are the "expected"
    /// failures the JSON-RPC server reports as code 400; everything else is a 500.
    pub fn is_workflow_error(&self) -> bool {
        matches!(
            self,
            Self::WorkflowNotFound { .. }
                | Self::WorkflowFailed { .. }
                | Self::WorkflowUnknown { .. }
        )
    }
}

/// How an action can fail. Upstream: `ActionFailedError` (well-known) vs any other exception
/// (mapped to `WorkflowUnknownError`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ActionError {
    #[error("{0}")]
    Failed(String),
    #[error("{0}")]
    Unknown(String),
}

impl From<std::io::Error> for ActionError {
    fn from(e: std::io::Error) -> Self {
        ActionError::Unknown(e.to_string())
    }
}

impl From<LambdaBuilderError> for ActionError {
    fn from(e: LambdaBuilderError) -> Self {
        ActionError::Unknown(e.to_string())
    }
}
