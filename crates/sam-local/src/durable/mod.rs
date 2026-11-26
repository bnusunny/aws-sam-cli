//! Durable functions, local side: the emulator container and its client, and the output
//! formatters, for `sam local callback {succeed,fail,heartbeat}` and
//! `sam local execution {get,history,stop}`.
//!
//! - [`client`][client]: `DurableFunctionsClient` (`samcli/lib/clients/lambda_client.py`).
//! - [`emulator`][emulator]: `DurableFunctionsEmulatorContainer` and `DurableContext`
//!   (`samcli/local/docker/durable_functions_emulator_container.py`,
//!   `samcli/commands/local/cli_common/durable_context.py`).
//! - [`format`][format]: `samcli/lib/utils/durable_formatters.py`.
//! - [`invoke`][invoke]: `DurableLambdaContainer` and `DurableCallbackHandler` (durable
//!   `sam local invoke`, start-api and start-lambda).
//! - [`shapes`][shapes], [`pytime`][pytime]: botocore's response parse and Python datetime text.

pub mod client;
pub mod emulator;
pub mod format;
pub mod invoke;
pub mod pytime;
pub mod shapes;

pub use client::{DurableError, DurableFunctionsClient};
pub use emulator::{with_durable_context, DurableEmulator, EmulatorConfig};
