//! Command dispatch. Each ported leaf has its own module and is listed in [`IMPLEMENTED`]
//! (which the M2 harness reads); the rest exit 2 "not implemented".

mod build;
mod common;
mod delete;
mod deploy;
pub mod docs;
pub mod init;
mod local_callback;
mod local_execution;
mod local_generate_event;
mod local_invoke;
mod local_start_api;
mod local_start_lambda;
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
    &["local", "start-api"],
    &["local", "start-lambda"],
    &["package"],
    &["deploy"],
    &["delete"],
    &["local", "generate-event"],
    &["local", "callback", "fail"],
    &["local", "callback", "heartbeat"],
    &["local", "callback", "succeed"],
    &["local", "execution", "get"],
    &["local", "execution", "history"],
    &["local", "execution", "stop"],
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
    (&["package"], "--signing-profiles"),
    (&["package"], "PackageType: Image functions"),
    (&["deploy"], "--guided"),
    (&["deploy"], "--signing-profiles"),
    (&["deploy"], "--resolve-image-repos"),
    (
        &["local", "start-api"],
        "--language-extensions / SAM_CLI_ENABLE_LANGUAGE_EXTENSIONS",
    ),
    (
        &["local", "start-api"],
        "--ssl-cert-file / --ssl-key-file (HTTPS)",
    ),
    (
        &["local", "start-api"],
        "--hook-name / --terraform-plan-file",
    ),
    (&["local", "start-api"], "--skip-prepare-infra"),
    (&["local", "start-api"], "--debug-function"),
    (&["local", "start-api"], "--shutdown"),
    (
        &["local", "start-api"],
        "warm-container code watching (only the --no-watch behaviour exists)",
    ),
    (
        &["local", "start-lambda"],
        "--language-extensions / SAM_CLI_ENABLE_LANGUAGE_EXTENSIONS",
    ),
    (
        &["local", "start-lambda"],
        "--hook-name / --terraform-plan-file",
    ),
    (&["local", "start-lambda"], "--skip-prepare-infra"),
    (
        &["local", "start-lambda"],
        "warm-container code watching (only the --no-watch behaviour exists)",
    ),
    (
        &["local", "start-lambda"],
        "durable-function endpoints (answer 500 ServiceException)",
    ),
    (
        &["local", "start-lambda"],
        "--shutdown (the shutdown event always fires)",
    ),
    (&["local", "invoke"], DURABLE_REFUSED),
    (&["local", "start-api"], DURABLE_REFUSED),
    (&["local", "start-lambda"], DURABLE_REFUSED),
    (
        &["pipeline", "bootstrap"],
        "--permissions-provider oidc creating a new IAM OIDC identity provider (TLS thumbprint download)",
    ),
    (&["init"], "interactive EventBridge schema template (eventBridge-schema-app: AWS profile/region prompt and EventBridge Schemas API calls)"),
    (&["init"], "--tracing / --application-insights / --structured-logging on a template using YAML constructs outside the ruamel round-trip emulation (%YAML/%TAG directives, anchors/aliases, collection/bool/float/null mapping keys, explicit !! tags, verbatim/named tag handles or %-escapes in tags, hex/octal/binary/underscored ints, exponent/inf/nan floats, timestamps with a time, a comment after a block scalar indicator)"),
    (&["init"], "SAM CLI's bundled templates (app-templates repo unavailable, or runtime absent from the manifest)"),
    (&["init"], "--location http(s) zip URL"),
    // Shared cookiecutter port (`crate::cookiecutter`), for both init and pipeline init.
    (&["init"], "templates with hooks (pre_prompt / pre_gen_project / post_gen_project; .sh hooks run upstream, only .py ones are refused there)"),
    (&["init"], "Mercurial (hg+) template locations"),
    (&["init"], "nested cookiecutter templates (`templates` in cookiecutter.json)"),
    (&["init"], "cookiecutter's built-in Jinja extensions (jsonify, random_ascii_string, slugify, now/time, uuid4) and `_extensions`"),
    (&["pipeline", "init"], "templates with hooks (pre_prompt / pre_gen_project / post_gen_project; .sh hooks run upstream, only .py ones are refused there)"),
    (&["pipeline", "init"], "nested cookiecutter templates (`templates` in cookiecutter.json)"),
    (&["pipeline", "init"], "cookiecutter's built-in Jinja extensions (jsonify, random_ascii_string, slugify, now/time, uuid4) and `_extensions`"),
    (
        &["pipeline", "init"],
        "--bootstrap / interactive stage setup with --permissions-provider oidc creating a new IAM OIDC identity provider (TLS thumbprint download)",
    ),
];

/// Review H2: upstream invokes `DurableConfig` functions through the durable emulator; sam-rs
/// refuses them by name (`sam_local::invoke::refuse_durable`) instead of running them as
/// plain Lambdas.
const DURABLE_REFUSED: &str = "DurableConfig functions (durable invoke through the emulator)";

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
pub(crate) fn language_extensions_enabled(inv: &Invocation) -> bool {
    match inv.get("language_extensions").as_bool() {
        Some(b) => b,
        None => std::env::var("SAM_CLI_ENABLE_LANGUAGE_EXTENSIONS")
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")),
    }
}

pub async fn run(inv: &Invocation) -> CmdResult {
    tracing::debug!(path = ?inv.spec.path, "dispatching");
    // language-extensions hook: validate, local invoke, package and deploy pass the
    // resolved flag into `cfn-language-extensions` (through sam-translator, sam-local and
    // sam-deploy). `sam build` still refuses it: upstream writes the built artifact paths
    // back into the `Fn::ForEach` form (`build_context.py` / `_update_foreach_*`), which is
    // not ported yet (review F2).
    if inv.spec.path == ["build"] && language_extensions_enabled(inv) {
        return Err(user(
            "sam build --language-extensions (SAM_CLI_ENABLE_LANGUAGE_EXTENSIONS) is not implemented yet in sam-rs: writing built artifacts back into Fn::ForEach templates is not ported",
        ));
    }
    let r = dispatch(inv).await;
    // Every exit path (normal, error, signal) removes the Lambda containers this process
    // created and still has (none registered: no Docker call).
    sam_local::docker::shutdown_all().await;
    r
}

async fn dispatch(inv: &Invocation) -> CmdResult {
    match inv.spec.path {
        ["validate"] => validate::run(inv).await,
        ["build"] => build::run(inv).await,
        ["local", "invoke"] => local_invoke::run(inv).await,
        ["local", "start-api"] => local_start_api::run(inv).await,
        ["local", "start-lambda"] => local_start_lambda::run(inv).await,
        ["package"] => package::run(inv).await,
        ["deploy"] => deploy::run(inv).await,
        ["delete"] => delete::run(inv).await,
        ["local", "generate-event"] => local_generate_event::run(inv).await,
        ["local", "callback", "fail"] => local_callback::fail(inv).await,
        ["local", "callback", "heartbeat"] => local_callback::heartbeat(inv).await,
        ["local", "callback", "succeed"] => local_callback::succeed(inv).await,
        ["local", "execution", "get"] => local_execution::get(inv).await,
        ["local", "execution", "history"] => local_execution::history(inv).await,
        ["local", "execution", "stop"] => local_execution::stop(inv).await,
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
