//! Local emulation: `sam local invoke | start-api | start-lambda | generate-event`.
//!
//! Planned modules (upstream in parentheses):
//! - `docker`: container lifecycle via `bollard` (`samcli/local/docker`).
//! - `lambdafn` / `runtime`: function config, env vars, RIE (`samcli/local/lambdafn`, `samcli/local/rapid`).
//! - `layers`: layer download/cache (`samcli/local/layers`).
//! - `apigw`: local API Gateway on `axum` (`samcli/local/apigw`).
//! - `lambda_service`: local Lambda Invoke endpoint on `axum` (`samcli/local/lambda_service`).
//! - `events`: `generate-event` templates (`samcli/lib/generated_sample_events`).

use sam_common::{Error, Result};

/// Default local API port, as upstream `sam local start-api`.
pub const DEFAULT_API_PORT: u16 = 3000;
/// Default local Lambda endpoint port, as upstream `sam local start-lambda`.
pub const DEFAULT_LAMBDA_PORT: u16 = 3001;
/// Default bind host. Local emulators bind loopback only.
pub const DEFAULT_HOST: &str = "127.0.0.1";

/// Invoke one function once. Not ported yet.
pub fn invoke(_function_id: Option<&str>) -> Result<()> {
    Err(Error::NotImplemented("local invoke".into()))
}
