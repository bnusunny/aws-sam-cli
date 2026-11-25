//! Everything that talks to AWS on the user's behalf: `package`, `deploy`, `delete`,
//! `sync`, `publish`, `list`, `logs`, `traces`, `remote` and `pipeline bootstrap`.
//!
//! Planned modules (upstream in parentheses):
//! - `package`: walk packageable properties, zip/upload to S3/ECR (`samcli/lib/package`).
//! - `deploy`: change sets, event streaming, guided prompts (`samcli/lib/deploy`).
//! - `bootstrap`: managed `aws-sam-cli-managed-default` stack (`samcli/lib/bootstrap`).
//! - `sync`: watch + incremental flows (`samcli/lib/sync`).
//! - `observability`: logs/traces pullers (`samcli/lib/observability`).
//! - `remote_invoke`: Lambda/SFN/SQS/Kinesis executors (`samcli/lib/remote_invoke`).
//!
//! AWS access goes through `aws-sdk-rust`, added per service as each module lands.

use sam_common::{Error, Result};

/// Name of the managed bootstrap stack upstream creates for artifacts.
pub const MANAGED_STACK_NAME: &str = "aws-sam-cli-managed-default";

/// Deploy a template. Not ported yet.
pub fn deploy(stack_name: &str) -> Result<()> {
    Err(Error::NotImplemented(format!("deploy {stack_name}")))
}
