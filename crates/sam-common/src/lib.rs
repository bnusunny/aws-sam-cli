//! Code shared by every sam-rs crate: the error type, `samconfig.toml` handling, the
//! telemetry hook and the terminal [`console`] (click's `echo` / `confirm`).
//!
//! Upstream: `samcli/lib/config`, `samcli/commands/exceptions.py`, `samcli/lib/telemetry`.

pub mod aws;
pub mod config;
pub mod console;
pub mod error;
pub mod random;
pub mod samconfig;
pub mod telemetry;
pub mod zip_name;

pub use error::{Error, Result};
