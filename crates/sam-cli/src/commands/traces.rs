//! `sam traces` (r7, upstream `samcli/commands/traces`).

use super::{CmdError, CmdResult};
use crate::params::Invocation;

pub async fn run(inv: &Invocation) -> CmdResult {
    Err(CmdError::Sam(sam_common::Error::NotImplemented(format!(
        "sam {}",
        inv.spec.path.join(" ")
    ))))
}
