//! Local emulation for sam-rs: `sam local invoke | start-api | start-lambda | generate-event`.
//!
//! Ported so far: [`intrinsics`], the CLI-side intrinsic resolver
//! (`samcli/lib/intrinsic_resolver`).

pub mod intrinsics;

/// Default local API port, as upstream `sam local start-api`.
pub const DEFAULT_API_PORT: u16 = 3000;
/// Default local Lambda endpoint port, as upstream `sam local start-lambda`.
pub const DEFAULT_LAMBDA_PORT: u16 = 3001;
/// Default bind host. Local emulators bind loopback only.
pub const DEFAULT_HOST: &str = "127.0.0.1";
