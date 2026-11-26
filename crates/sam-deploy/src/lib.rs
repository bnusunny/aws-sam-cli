//! `sam package`, `sam deploy` and `sam delete` as a library (upstream
//! `samcli/lib/package`, `samcli/lib/deploy`, `samcli/commands/{package,deploy,delete}`).
//! Later phases add `sync`, `publish`, `list`, `logs`, `traces`, `remote` and
//! `pipeline bootstrap` here.
//!
//! Entry points:
//! - [`package()`] with [`PackageOptions`] + [`package::Clients`]
//! - [`deploy()`] with [`DeployOptions`] + [`deploy::DeployClients`]
//! - [`delete()`] with [`DeleteOptions`] + [`delete::DeleteClients`]
//!
//! AWS is reached only through the `sam_common::aws::{s3, cloudformation, ecr}` traits
//! (in-memory fakes and recorded-response replays live next to them); Docker through
//! [`uploaders::ImageClient`]. All output goes through a [`Console`]. See
//! `crates/sam-deploy/API.md` for the CLI wiring contract.

pub mod archive;
pub mod bootstrap;
pub mod companion_stack;
pub mod console;
pub mod delete;
pub mod deploy;
pub mod deployer;
pub mod error;
pub mod exporter;
pub mod lang_ext;
pub mod list;
pub mod observability;
pub mod package;
pub mod paths;
pub mod publish;
pub mod pyyaml;
pub mod remote;
pub mod sdk;
pub mod sync;
pub mod sync_flows;
pub mod table;
pub mod uploaders;
pub mod web_function_code_bucket;

pub use console::Console;
pub use delete::{delete, DeleteOptions, DeleteOutcome};
pub use deploy::{deploy, DeployOptions, DeployOutcome};
pub use error::{DeployError, Result};
pub use package::{package, PackageOptions, PackageOutput};

/// Name of the managed bootstrap stack upstream creates for artifacts.
pub const MANAGED_STACK_NAME: &str = bootstrap::SAM_CLI_STACK_NAME;
