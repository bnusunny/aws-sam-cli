//! Command dispatch. Every leaf is still a stub; each moves to its own module as it is
//! ported and is then listed in [`IMPLEMENTED`] (which the M2 harness reads).

use sam_common::{Error, Result};

use crate::params::Invocation;

/// Leaf commands with a real implementation (M2 counts a command only once it is here).
pub const IMPLEMENTED: &[&[&str]] = &[];

pub fn is_implemented(path: &[&str]) -> bool {
    IMPLEMENTED.contains(&path)
}

pub async fn run(inv: &Invocation) -> Result<()> {
    tracing::debug!(path = ?inv.spec.path, "dispatching");
    Err(Error::NotImplemented(format!(
        "sam {}",
        inv.spec.path.join(" ")
    )))
}
