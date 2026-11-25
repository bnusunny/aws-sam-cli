//! Telemetry stub.
//!
//! Upstream (`samcli/lib/telemetry`) sends usage metrics unless
//! `SAM_CLI_TELEMETRY=0`. sam-rs sends nothing: this module only records what would be
//! emitted, so the call sites exist when a real sink is decided.
//! shortcut: no-op sink, replace once a telemetry endpoint and opt-in policy are agreed.

/// Environment variable upstream uses to opt out.
pub const TELEMETRY_ENV: &str = "SAM_CLI_TELEMETRY";

/// One command-run event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRun {
    pub command: String,
    pub exit_code: i32,
}

/// Whether telemetry is enabled. Always `false` until a sink exists.
pub fn enabled() -> bool {
    false
}

/// Record a command run. Currently a no-op.
pub fn emit(_event: &CommandRun) {}
