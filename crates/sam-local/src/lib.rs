//! Local emulation for sam-rs. Ported: `sam local invoke` ([`local_invoke`]), the API
//! Gateway emulation behind `sam local start-api` ([`apigw`]), `sam local generate-event`'s
//! sample events ([`events`]) and the durable-functions client ([`durable`]).
//!
//! Stacks, functions and layers from raw templates, the `Globals` merge and the CLI-side
//! intrinsic resolver (`samcli/lib/providers`, `samcli/lib/intrinsic_resolver`) are in the
//! `sam-providers` crate.
//!
//! Modules (upstream in parentheses):
//! - [`env_vars`]: container environment (`samcli/local/lambdafn/env_vars.py`).
//! - [`runtime`]: runtimes, base images, debug entrypoints (`samcli/local/docker/lambda_image.py`,
//!   `lambda_debug_settings.py`).
//! - [`docker`]: rapid overlay image with upstream's prebuilt RIE, containers, RIE HTTP invoke
//!   (`samcli/local/docker`).
//! - [`events`]: sample event payloads (`samcli/lib/generated_sample_events`).
//! - [`engine`]: Docker or Finch (`container_client_factory.py`, `platform_config.py`).
//! - [`invoke`]: the invoke flow, cold and warm (`samcli/commands/local/lib/local_lambda.py`,
//!   `samcli/local/lambdafn/runtime.py`).
//!
//! Safety: container ports are published on loopback only; the library never reads AWS
//! credentials or calls AWS (containers get dummy credentials unless the caller passes some).

pub mod apigw;
pub mod docker;
pub mod durable;
pub mod engine;
pub mod env_vars;
pub mod events;
pub mod http_server;
pub mod invoke;
pub mod lambda_service;
pub mod layers;
mod pyjson_redump;
pub mod runtime;
pub mod unzip;
pub mod watch;

pub use env_vars::AwsCreds;
pub use invoke::{
    local_invoke, InvokeOutput, LocalInvokeOptions, LocalLambdaRunner, WarmContainers,
};
pub use runtime::DebugOptions;

pub(crate) use sam_providers::py_repr;

/// Default local API port, as upstream `sam local start-api`.
pub const DEFAULT_API_PORT: u16 = 3000;
/// Default local Lambda endpoint port, as upstream `sam local start-lambda`.
pub const DEFAULT_LAMBDA_PORT: u16 = 3001;
/// Default bind host. Local emulators bind loopback only.
pub const DEFAULT_HOST: &str = "127.0.0.1";

/// Errors from local emulation.
#[derive(Debug, thiserror::Error)]
pub enum LocalError {
    /// Bad input or template (upstream `UserException`, exit 1).
    #[error("{0}")]
    User(String),
    #[error("{0}")]
    FunctionNotFound(String),
    /// Docker unreachable or a Docker API call failed.
    #[error("{0}")]
    Docker(String),
    /// RIE never answered (upstream `ContainerResponseException`).
    #[error("No response from invoke container")]
    NoResponse,
    /// RIE's port never opened (upstream `ContainerConnectionTimeoutException`).
    #[error("{0}")]
    ConnectionTimeout(String),
    /// The container was OOM-killed (upstream `ContainerFailureError`, exit 1). Upstream has
    /// already written RIE's body (`Runtime.ExitError`) to stdout when it raises, so callers
    /// print `stdout` before the error.
    #[error("Container invocation failed due to maximum memory usage")]
    OutOfMemory { stdout: Vec<u8> },
    /// `InvocationType` other than `RequestResponse`/`Event` (upstream
    /// `UnsupportedInvocationType`).
    #[error("{0}")]
    UnsupportedInvocationType(String),
    /// A mode sam-rs refuses by name (exit 2, `commands::REFUSED_MODES`).
    #[error("{0}")]
    NotImplemented(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl From<LocalError> for sam_common::Error {
    fn from(e: LocalError) -> Self {
        match e {
            LocalError::Io(io) => sam_common::Error::Io(io),
            LocalError::NotImplemented(m) => sam_common::Error::NotImplemented(m),
            other => sam_common::Error::User(other.to_string()),
        }
    }
}

impl From<sam_providers::ProviderError> for LocalError {
    fn from(e: sam_providers::ProviderError) -> Self {
        match e {
            sam_providers::ProviderError::User(m) => LocalError::User(m),
        }
    }
}
