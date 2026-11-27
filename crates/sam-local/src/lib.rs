//! Local emulation for sam-rs. Ported: `sam local invoke` ([`local_invoke`]), the API
//! Gateway emulation behind `sam local start-api` ([`apigw`]), `sam local generate-event`'s
//! sample events ([`events`]) and the durable-functions client ([`durable`]).
//!
//! Modules (upstream in parentheses):
//! - [`intrinsics`]: CLI-side intrinsic resolver (`samcli/lib/intrinsic_resolver`).
//! - [`providers`], [`globals`]: stacks, functions, layers from raw templates
//!   (`samcli/lib/providers`).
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
pub mod auth;
pub mod docker;
pub mod durable;
pub mod engine;
pub mod env_vars;
pub mod events;
pub mod globals;
pub mod http_server;
pub mod intrinsics;
pub mod invoke;
pub mod lambda_service;
pub mod layers;
pub mod providers;
mod pyjson_redump;
pub mod runtime;
pub mod unzip;
pub mod watch;

pub use env_vars::AwsCreds;
pub use invoke::{
    local_invoke, InvokeOutput, LocalInvokeOptions, LocalLambdaRunner, WarmContainers,
};
pub use runtime::DebugOptions;

use serde_json::Value;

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

/// Python `repr()` of a JSON value, for messages upstream builds with `str(obj)`.
pub(crate) fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => sam_template::pyjson::number_repr(n),
        Value::String(s) => {
            // `repr(str)`: single quotes unless the text has a single quote and no double
            // quote; backslash, the quote and control characters escaped.
            let q = if s.contains('\'') && !s.contains('"') {
                '"'
            } else {
                '\''
            };
            let mut out = String::with_capacity(s.len() + 2);
            out.push(q);
            for c in s.chars() {
                match c {
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if c == q => {
                        out.push('\\');
                        out.push(c);
                    }
                    c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                        out.push_str(&format!("\\x{:02x}", c as u32))
                    }
                    c => out.push(c),
                }
            }
            out.push(q);
            out
        }
        Value::Array(a) => format!("[{}]", a.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(m) => format!(
            "{{{}}}",
            m.iter()
                .map(|(k, v)| format!("{}: {}", py_repr(&Value::String(k.clone())), py_repr(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn py_repr_escapes_like_python() {
        let r = |s: &str| py_repr(&Value::String(s.into()));
        assert_eq!(r("a\nb"), "'a\\nb'");
        assert_eq!(r("it's"), "\"it's\"");
        assert_eq!(r("it's \"x\""), "'it\\'s \"x\"'");
        assert_eq!(r("t\tb\\"), "'t\\tb\\\\'");
        assert_eq!(r("\u{1}"), "'\\x01'");
    }
}
