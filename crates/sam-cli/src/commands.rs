//! Command dispatch. Each ported leaf has its own module and is listed in [`IMPLEMENTED`]
//! (which the M2 harness reads); the rest exit 2 "not implemented".

mod build;
mod common;
mod delete;
mod deploy;
mod local_callback;
mod local_execution;
mod local_generate_event;
mod local_invoke;
mod local_start_api;
mod local_start_lambda;
mod package;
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

pub async fn run(inv: &Invocation) -> CmdResult {
    tracing::debug!(path = ?inv.spec.path, "dispatching");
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
        path => Err(CmdError::Sam(Error::NotImplemented(format!(
            "sam {}",
            path.join(" ")
        )))),
    }
}
