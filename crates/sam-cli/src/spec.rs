//! The upstream command surface as data.
//!
//! `spec_data.rs` is generated from upstream's click tree (`tools/gen_spec.py`); the clap
//! tree (`cli.rs`), the samconfig merge (`params.rs`) and the parity harness (`parity.rs`)
//! all read it. Keeping the surface as a table rather than ~500 hand-written clap fields
//! keeps option names, defaults and env vars byte-identical to upstream, and lets the
//! merge mirror click's per-option semantics (default_map, flag pairs, `multiple`).

pub use crate::spec_data::{COMMANDS, UPSTREAM_VERSION};

/// One command or group (`path` is empty for the root `sam`).
#[derive(Debug)]
pub struct CommandSpec {
    pub path: &'static [&'static str],
    pub group: bool,
    pub hidden: bool,
    pub short_help: &'static str,
    pub help: &'static str,
    pub subcommands: &'static [&'static str],
    pub options: &'static [OptSpec],
    pub arguments: &'static [ArgSpec],
}

/// One click option.
#[derive(Debug)]
pub struct OptSpec {
    /// click parameter name (`stack_name`); also the samconfig key.
    pub name: &'static str,
    /// Long names, primary first (`--template-file`, `--template`).
    pub long: &'static [&'static str],
    /// Short names as click spells them, dash included; may be multi-character (`-ef`).
    pub short: &'static [&'static str],
    /// click declared a short name first (`-r`, `--runtime`); error hints follow that order.
    pub short_first: bool,
    /// The negative half of a `--x/--no-x` boolean pair.
    pub secondary: &'static [&'static str],
    pub flag: bool,
    /// Value a primary flag sets (click `flag_value`); only `--no-event` sets `false`.
    pub flag_sets: bool,
    pub multiple: bool,
    /// upstream `OptionNargs`: after its first value, the option keeps every following token
    /// up to the next one starting with `-` (`--parameter-overrides A=1 B=2`).
    pub nargs_greedy: bool,
    /// click `expose_value`; `false` for `--debug`, `--region`, `--profile`,
    /// `--beta-features` (handled by callbacks, absent from `ctx.params`, never saved).
    pub expose_value: bool,
    /// Parse-time check of upstream's option class (`ContainerOptions`, `ClickMutex`).
    pub constraint: Constraint,
    pub required: bool,
    pub hidden: bool,
    /// The shared `--output` structured-output option, never written by `--save-params`.
    pub structured_output: bool,
    pub envvar: Option<&'static str>,
    pub ty: ValueType,
    pub default: Dflt,
    pub help: &'static str,
}

/// One click positional argument.
#[derive(Debug)]
pub struct ArgSpec {
    pub name: &'static str,
    /// `nargs=-1`.
    pub many: bool,
    pub required: bool,
}

/// click parameter type (`param.type.name`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ValueType {
    Text,
    String,
    Path,
    Directory,
    Filename,
    Integer,
    Boolean,
    Choice {
        choices: &'static [&'static str],
        case_sensitive: bool,
    },
    /// samcli custom types, named by their click `name` (`list,object,string`); kept as
    /// raw strings here and parsed by the command that owns them.
    Custom(&'static str),
}

/// What an option's `handle_parse_result` checks upstream. "Given" means present in click's
/// parser `opts`: on the command line (an env var or samconfig value does not count).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Constraint {
    None,
    /// `ContainerOptions` (`sam build`): needs `--use-container` (or `--no-use-container`).
    NeedsUseContainer,
    /// `ClickMutex`: when given, none of `incompatible` may be, and one of the `required`
    /// combinations (if any) must be given in full.
    Mutex {
        required: &'static [&'static [&'static str]],
        required_hint: &'static str,
        incompatible: &'static [&'static str],
        incompatible_hint: &'static str,
    },
}

/// click default.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Dflt {
    None,
    Bool(bool),
    Int(i64),
    Str(&'static str),
    List(&'static [&'static str]),
    /// `Path.home() / rel`, resolved when the command runs (never the dump machine's home).
    Home(&'static str),
    /// An empty dict (`default={}`).
    Map,
}

impl Dflt {
    /// The home-relative default as a path string, for the current user.
    pub fn home_path(rel: &str) -> String {
        // Python's `Path.home()`: $HOME on POSIX, %USERPROFILE% on Windows.
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .unwrap_or_default();
        std::path::Path::new(&home)
            .join(rel)
            .to_string_lossy()
            .into_owned()
    }
}

impl CommandSpec {
    pub fn is_leaf(&self) -> bool {
        !self.group
    }

    pub fn option(&self, name: &str) -> Option<&'static OptSpec> {
        self.options.iter().find(|o| o.name == name)
    }

    /// The command names whose samconfig section this command reads
    /// (`ConfigProvider(section, cmd_names)`). Only `delete` overrides it upstream: it reads
    /// `[<env>.deploy.parameters]` (`delete/command.py:42`, `CONFIG_COMMAND = "deploy"`).
    pub fn config_path(&self) -> &'static [&'static str] {
        match self.path {
            ["delete"] => &["deploy"],
            p => p,
        }
    }

    /// samconfig section key (`local_start_api`), upstream `SamConfig.to_key`.
    pub fn config_key(&self) -> String {
        sam_common::samconfig::to_key(self.config_path())
    }
}

impl OptSpec {
    /// Display name used in click error messages (`'--stack-name'`).
    pub fn display(&self) -> &'static str {
        self.long
            .first()
            .or(self.short.first())
            .copied()
            .unwrap_or(self.name)
    }

    /// click `Option.get_error_hint`: every spelling quoted, `'--port' / '-p'`.
    pub fn error_hint(&self) -> String {
        let (first, second) = if self.short_first {
            (self.short, self.long)
        } else {
            (self.long, self.short)
        };
        first
            .iter()
            .chain(second)
            .map(|n| format!("'{n}'"))
            .collect::<Vec<_>>()
            .join(" / ")
    }

    /// The clap id of the `--no-x` half of a boolean pair.
    pub fn secondary_id(&self) -> String {
        format!("{}/no", self.name)
    }
}

/// Looks a command up by its path (`["local", "invoke"]`).
pub fn find(path: &[&str]) -> Option<&'static CommandSpec> {
    COMMANDS.iter().find(|c| c.path == path)
}

/// Every leaf command (37 in upstream 1.174.1).
pub fn leaves() -> impl Iterator<Item = &'static CommandSpec> {
    COMMANDS.iter().filter(|c| c.is_leaf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_has_upstream_totals() {
        assert_eq!(leaves().count(), 37);
        let longs: usize = leaves().flat_map(|c| c.options).map(|o| o.long.len()).sum();
        assert_eq!(longs, 518);
    }

    #[test]
    fn every_group_lists_existing_children() {
        for c in COMMANDS.iter().filter(|c| c.group) {
            for s in c.subcommands {
                let mut p = c.path.to_vec();
                p.push(s);
                assert!(find(&p).is_some(), "{p:?}");
            }
        }
    }
}
