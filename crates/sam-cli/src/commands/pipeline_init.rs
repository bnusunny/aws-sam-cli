//! `sam pipeline init` (upstream samcli/commands/pipeline/init). Scaffold: filled in by its owner.

use sam_common::Error;

use super::{CmdError, CmdResult};
use crate::params::Invocation;

pub async fn run(_inv: &Invocation) -> CmdResult {
    Err(CmdError::Sam(Error::NotImplemented(
        "sam pipeline init".into(),
    )))
}
