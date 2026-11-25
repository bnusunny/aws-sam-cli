//! `samconfig.toml` model.
//!
//! Upstream layout (`samcli/lib/config/samconfig.py`):
//!
//! ```toml
//! version = 0.1
//! [default.deploy.parameters]
//! stack_name = "app"
//! [default.global.parameters]
//! region = "us-east-1"
//! ```
//!
//! i.e. `<env>.<command>.parameters.<key> = <value>`, where `<command>` is the command
//! path joined by `_` (`local_start_api`) and `global` applies to every command.

use std::collections::BTreeMap;
use std::path::Path;

use crate::{Error, Result};

/// Default file name looked up next to the template.
pub const DEFAULT_CONFIG_FILE: &str = "samconfig.toml";
/// Default environment name.
pub const DEFAULT_ENV: &str = "default";
/// Section that applies to every command.
pub const GLOBAL_SECTION: &str = "global";

/// A parsed `samconfig.toml`. Values stay as raw TOML so each command can apply its own
/// typing when it merges them under its CLI flags.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SamConfig {
    pub version: Option<f64>,
    envs: BTreeMap<String, toml::Table>,
}

impl SamConfig {
    pub fn parse(text: &str, path: &str) -> Result<Self> {
        let mut table: toml::Table = text.parse().map_err(|e: toml::de::Error| Error::Config {
            path: path.to_owned(),
            message: e.message().to_owned(),
        })?;
        let version = table.remove("version").and_then(|v| v.as_float());
        let envs = table
            .into_iter()
            .filter_map(|(k, v)| match v {
                toml::Value::Table(t) => Some((k, t)),
                _ => None,
            })
            .collect();
        Ok(Self { version, envs })
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)?;
        Self::parse(&text, &path.display().to_string())
    }

    /// Parameters for `command` (e.g. `["local", "start-api"]`) in `env`, with the
    /// `global` section underneath the command-specific one.
    pub fn parameters(&self, env: &str, command: &[&str]) -> toml::Table {
        let section = command.join("_").replace('-', "_");
        let get = |name: &str| -> Option<&toml::Table> {
            self.envs
                .get(env)?
                .get(name)?
                .as_table()?
                .get("parameters")?
                .as_table()
        };
        let mut merged = get(GLOBAL_SECTION).cloned().unwrap_or_default();
        if let Some(specific) = get(&section) {
            merged.extend(specific.clone());
        }
        merged
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
version = 0.1
[default.global.parameters]
region = "us-east-1"
stack_name = "global-stack"
[default.deploy.parameters]
stack_name = "app"
capabilities = "CAPABILITY_IAM"
[default.local_start_api.parameters]
port = 3001
"#;

    #[test]
    fn command_section_overrides_global() {
        let cfg = SamConfig::parse(SAMPLE, "samconfig.toml").unwrap();
        assert_eq!(cfg.version, Some(0.1));
        let p = cfg.parameters(DEFAULT_ENV, &["deploy"]);
        assert_eq!(p["stack_name"].as_str(), Some("app"));
        assert_eq!(p["region"].as_str(), Some("us-east-1"));
    }

    #[test]
    fn hyphenated_subcommand_maps_to_underscore_section() {
        let cfg = SamConfig::parse(SAMPLE, "samconfig.toml").unwrap();
        let p = cfg.parameters(DEFAULT_ENV, &["local", "start-api"]);
        assert_eq!(p["port"].as_integer(), Some(3001));
    }

    #[test]
    fn invalid_toml_is_a_config_error() {
        let err = SamConfig::parse("[default", "x.toml").unwrap_err();
        assert!(matches!(err, Error::Config { .. }));
        assert_eq!(err.exit_code(), 1);
    }
}
