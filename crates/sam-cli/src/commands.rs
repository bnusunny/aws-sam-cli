//! Command dispatch. Each ported leaf has its own module and is listed in [`IMPLEMENTED`]
//! (which the M2 harness reads); the rest exit 2 "not implemented".

mod build;
mod common;
mod delete;
mod deploy;
pub mod docs;
pub mod init;
mod local_invoke;
mod package;
mod pipeline_bootstrap;
mod pipeline_init;
mod prompt;
mod validate;

pub mod types;

use sam_common::Error;

use crate::params::Invocation;

/// Leaf commands with a real implementation (M2 counts a command only once it is here).
pub const IMPLEMENTED: &[&[&str]] = &[
    &["validate"],
    &["build"],
    &["local", "invoke"],
    &["package"],
    &["deploy"],
    &["delete"],
    &["docs"],
    &["pipeline", "bootstrap"],
    &["pipeline", "init"],
    &["init"],
];

pub fn is_implemented(path: &[&str]) -> bool {
    IMPLEMENTED.contains(&path)
}

/// How a command failed, for the exit code and the error print.
#[derive(Debug)]
pub enum CmdError {
    /// Upstream `UserException` and friends: `Error: <msg>`, exit 1 (or the error's code).
    Sam(Error),
    /// click `UsageError` / `BadParameter` raised inside the command: printed with the
    /// command's usage frame, exit 2.
    Usage(String),
    /// The command already printed what upstream prints; exit with this code.
    Exit(i32),
}

impl From<Error> for CmdError {
    fn from(e: Error) -> Self {
        CmdError::Sam(e)
    }
}

impl From<std::io::Error> for CmdError {
    fn from(e: std::io::Error) -> Self {
        CmdError::Sam(Error::Io(e))
    }
}

pub type CmdResult<T = ()> = Result<T, CmdError>;

/// `UserException(msg)`.
pub(crate) fn user(msg: impl Into<String>) -> CmdError {
    CmdError::Sam(Error::User(msg.into()))
}

/// Upstream options and input modes an implemented command refuses or does not support yet,
/// as `(command path, mode)`. The M2 strict reading counts a command as WORKING only when it
/// has no entry here; each entry is refused loudly at run time, never ignored.
pub const REFUSED_MODES: &[(&[&str], &str)] = &[
    (
        &["validate"],
        "--language-extensions / SAM_CLI_ENABLE_LANGUAGE_EXTENSIONS",
    ),
    (
        &["build"],
        "--language-extensions / SAM_CLI_ENABLE_LANGUAGE_EXTENSIONS",
    ),
    (&["build"], "--use-container"),
    (&["build"], "--cached"),
    (&["build"], "--hook-name"),
    (&["build"], "PackageType: Image functions"),
    (
        &["build"],
        "nested stacks (AWS::Serverless::Application / AWS::CloudFormation::Stack)",
    ),
    (
        &["local", "invoke"],
        "--language-extensions / SAM_CLI_ENABLE_LANGUAGE_EXTENSIONS",
    ),
    (
        &["package"],
        "--language-extensions / SAM_CLI_ENABLE_LANGUAGE_EXTENSIONS",
    ),
    (&["package"], "--signing-profiles"),
    (&["package"], "PackageType: Image functions"),
    (
        &["deploy"],
        "--language-extensions / SAM_CLI_ENABLE_LANGUAGE_EXTENSIONS",
    ),
    (&["deploy"], "--guided"),
    (&["deploy"], "--signing-profiles"),
    (&["deploy"], "--resolve-image-repos"),
    (
        &["pipeline", "bootstrap"],
        "--permissions-provider oidc creating a new IAM OIDC identity provider (TLS thumbprint download)",
    ),
    (&["init"], "interactive EventBridge schema template (eventBridge-schema-app: AWS profile/region prompt and EventBridge Schemas API calls)"),
    (&["init"], "--tracing / --application-insights / --structured-logging on a template using YAML constructs outside the ruamel round-trip emulation (%YAML/%TAG directives, anchors/aliases, collection/bool/float/null mapping keys, explicit !! tags, verbatim/named tag handles or %-escapes in tags, hex/octal/binary/underscored ints, exponent/inf/nan floats, timestamps with a time, a comment after a block scalar indicator)"),
    (&["init"], "SAM CLI's bundled templates (app-templates repo unavailable, or runtime absent from the manifest)"),
    (&["init"], "--location http(s) zip URL"),
];

/// The refused modes of one command.
pub fn refused_modes(path: &[&str]) -> Vec<&'static str> {
    REFUSED_MODES
        .iter()
        .filter(|(p, _)| *p == path)
        .map(|(_, m)| *m)
        .collect()
}

/// `resolve_language_extensions_enabled`: the flag wins (tri-state), else
/// `SAM_CLI_ENABLE_LANGUAGE_EXTENSIONS` in `1`/`true`/`yes` (trimmed, any case).
fn language_extensions_enabled(inv: &Invocation) -> bool {
    match inv.get("language_extensions").as_bool() {
        Some(b) => b,
        None => std::env::var("SAM_CLI_ENABLE_LANGUAGE_EXTENSIONS")
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")),
    }
}

pub async fn run(inv: &Invocation) -> CmdResult {
    tracing::debug!(path = ?inv.spec.path, "dispatching");
    // language-extensions hook: the single call site where `crates/cfn-language-extensions`
    // (r6/language-extensions) plugs in, expanding the template before the SAM transform /
    // the providers of validate, build, local invoke, package and deploy. Until that crate
    // merges, the flag and its env var fail loudly instead of being ignored.
    if inv.spec.option("language_extensions").is_some() && language_extensions_enabled(inv) {
        return Err(user(
            "--language-extensions (SAM_CLI_ENABLE_LANGUAGE_EXTENSIONS) is not implemented yet in sam-rs: AWS::LanguageExtensions expansion lands with crates/cfn-language-extensions",
        ));
    }
    match inv.spec.path {
        ["validate"] => validate::run(inv).await,
        ["build"] => build::run(inv).await,
        ["local", "invoke"] => local_invoke::run(inv).await,
        ["package"] => package::run(inv).await,
        ["deploy"] => deploy::run(inv).await,
        ["delete"] => delete::run(inv).await,
        ["init"] => init::run(inv).await,
        ["docs"] => docs::run(inv).await,
        ["pipeline", "bootstrap"] => pipeline_bootstrap::run(inv).await,
        ["pipeline", "init"] => pipeline_init::run(inv).await,
        path => Err(CmdError::Sam(Error::NotImplemented(format!(
            "sam {}",
            path.join(" ")
        )))),
    }
}
