//! Code shared by every sam-rs crate: the error type, `samconfig.toml` handling and
//! the telemetry hook.
//!
//! Upstream: `samcli/lib/config`, `samcli/commands/exceptions.py`, `samcli/lib/telemetry`.

pub mod aws;
pub mod config;
pub mod error;
pub mod samconfig;
pub mod telemetry;

pub use error::{Error, Result};
