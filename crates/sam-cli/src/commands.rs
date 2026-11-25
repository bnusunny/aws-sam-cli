//! Command dispatch. Each ported leaf has its own module and is listed in [`IMPLEMENTED`]
//! (which the M2 harness reads); the rest exit 2 "not implemented".

mod build;
mod common;
mod delete;
mod deploy;
mod list;
mod local_invoke;
mod logs;
mod package;
mod publish;
mod remote_durable;
mod remote_invoke;
mod remote_test_event;
mod sync;
mod traces;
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
    // r7 cloud commands.
    &["sync"],
    &["logs"],
    &["traces"],
    &["publish"],
    &["list", "endpoints"],
    &["list", "resources"],
    &["list", "stack-outputs"],
    &["remote", "invoke"],
    &["remote", "callback", "fail"],
    &["remote", "callback", "heartbeat"],
    &["remote", "callback", "succeed"],
    &["remote", "execution", "get"],
    &["remote", "execution", "history"],
    &["remote", "execution", "stop"],
    &["remote", "test-event", "delete"],
    &["remote", "test-event", "get"],
    &["remote", "test-event", "list"],
    &["remote", "test-event", "put"],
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
        ["package"] => package::run(inv).await,
        ["deploy"] => deploy::run(inv).await,
        ["delete"] => delete::run(inv).await,
        ["sync"] => sync::run(inv).await,
        ["logs"] => logs::run(inv).await,
        ["traces"] => traces::run(inv).await,
        ["publish"] => publish::run(inv).await,
        ["list", _] => list::run(inv).await,
        ["remote", "invoke"] => remote_invoke::run(inv).await,
        ["remote", "test-event", _] => remote_test_event::run(inv).await,
        ["remote", "callback" | "execution", _] => remote_durable::run(inv).await,
        path => Err(CmdError::Sam(Error::NotImplemented(format!(
            "sam {}",
            path.join(" ")
        )))),
    }
}
