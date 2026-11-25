//! The `sam` clap tree, built from the upstream command table in [`crate::spec`].
//!
//! Mapping from click to clap, per option:
//!
//! - long names: the first is the clap long, the rest are visible aliases (`--template`);
//! - one-character shorts are clap shorts; click's multi-character shorts (`-ef`, `-bi`) have
//!   no clap equivalent, so [`rewrite_multi_char_shorts`] turns them into the long name
//!   before parsing (`-ef x` and `-ef=x`, as click accepts);
//! - boolean flags are `SetTrue`; a `--x/--no-x` pair is two args (`x`, `x/no`) that override
//!   each other, so the last one given wins, as in click;
//! - `multiple=True` is `Append`; other options may repeat, last value wins (click);
//! - option values may start with `-` (click consumes the next token unconditionally);
//! - `required` (options and positionals) is not a clap requirement: samconfig can supply
//!   them, so the check runs after the samconfig merge ([`crate::params`]).
//!
//! Upstream: `samcli/cli/main.py`, `samcli/cli/command.py`, each command's click options.

use std::ffi::OsString;

use clap::builder::{BoolishValueParser, PossibleValuesParser};
use clap::{Arg, ArgAction, Command};

use crate::spec::{self, CommandSpec, Dflt, OptSpec, ValueType};

/// Builds the whole `sam` command tree.
pub fn build() -> Command {
    let root = spec::find(&[]).expect("root command in table");
    build_command(root, "sam")
        .bin_name("sam")
        .disable_version_flag(true)
        .about(first_line(root.help))
}

fn build_command(c: &'static CommandSpec, name: &'static str) -> Command {
    let about = if c.short_help.is_empty() {
        first_line(c.help)
    } else {
        c.short_help
    };
    let mut cmd = Command::new(name)
        .about(about)
        .long_about(c.help)
        .hide(c.hidden)
        .args_override_self(true)
        .disable_help_subcommand(true)
        .max_term_width(100);
    for o in c.options {
        cmd = cmd.args(option_args(o));
    }
    for a in c.arguments {
        // Required positionals are checked after the samconfig merge too (click's default_map
        // can supply arguments), so clap does not enforce them.
        let arg = Arg::new(a.name).value_name(a.name.to_uppercase());
        cmd = cmd.arg(if a.many {
            arg.num_args(0..).action(ArgAction::Append)
        } else {
            arg.action(ArgAction::Set)
        });
    }
    if c.path.last() == Some(&"generate-event") {
        // shortcut: the ~90 `<service> <event>` subcommands are data-driven (event-mapping.json)
        // and land with the generate-event port; until then accept and pass them through.
        cmd = cmd.allow_external_subcommands(true);
    }
    for sub in c.subcommands {
        let mut path = c.path.to_vec();
        path.push(sub);
        let child = spec::find(&path).expect("subcommand in table");
        cmd = cmd.subcommand(build_command(child, sub));
    }
    cmd
}

fn first_line(text: &'static str) -> &'static str {
    text.lines().next().unwrap_or("")
}

/// click metavar-like value name.
fn value_name(ty: ValueType) -> &'static str {
    match ty {
        ValueType::Integer => "INTEGER",
        ValueType::Path => "PATH",
        ValueType::Directory => "DIRECTORY",
        ValueType::Filename => "FILENAME",
        ValueType::Choice { .. } => "CHOICE",
        ValueType::Text | ValueType::String | ValueType::Boolean | ValueType::Custom(_) => "TEXT",
    }
}

fn help_text(o: &OptSpec) -> String {
    let mut help = o.help.to_owned();
    let multi: Vec<&str> = multi_char_shorts(o).collect();
    if !multi.is_empty() {
        help.push_str(&format!(" [short: {}]", multi.join(", ")));
    }
    if o.required {
        help.push_str(" [required]");
    }
    help
}

fn multi_char_shorts(o: &OptSpec) -> impl Iterator<Item = &'static str> {
    o.short.iter().copied().filter(|s| s.len() > 2)
}

fn single_char_short(o: &OptSpec) -> Option<char> {
    o.short
        .iter()
        .find(|s| s.len() == 2)
        .and_then(|s| s.chars().nth(1))
}

fn strip_dashes(long: &'static str) -> &'static str {
    long.trim_start_matches('-')
}

/// clap args for one click option (two for a `--x/--no-x` pair).
fn option_args(o: &'static OptSpec) -> Vec<Arg> {
    let mut arg = Arg::new(o.name).help(help_text(o)).hide(o.hidden);
    if let Some((first, rest)) = o.long.split_first() {
        arg = arg.long(strip_dashes(first));
        for alias in rest {
            arg = arg.visible_alias(strip_dashes(alias));
        }
    }
    if let Some(c) = single_char_short(o) {
        arg = arg.short(c);
    }
    if let Some(env) = o.envvar {
        arg = arg.env(env);
    }
    if o.flag {
        arg = arg
            .action(ArgAction::SetTrue)
            .value_parser(BoolishValueParser::new());
    } else {
        arg = arg
            .value_name(value_name(o.ty))
            .num_args(1)
            .allow_hyphen_values(true)
            .action(if o.multiple {
                ArgAction::Append
            } else {
                ArgAction::Set
            });
        match o.ty {
            ValueType::Choice {
                choices,
                case_sensitive,
            } => {
                arg = arg
                    .value_parser(PossibleValuesParser::new(choices.iter().copied()))
                    .ignore_case(!case_sensitive);
            }
            ValueType::Integer => arg = arg.value_parser(clap::value_parser!(i64)),
            _ => {}
        }
        arg = match o.default {
            Dflt::Str(s) => arg.default_value(s),
            Dflt::Int(i) => arg.default_value(i.to_string()),
            Dflt::List(l) => arg.default_values(l.iter().copied()),
            Dflt::None | Dflt::Bool(_) => arg,
        };
    }
    let Some((first, rest)) = o.secondary.split_first() else {
        return vec![arg];
    };
    let id = o.secondary_id();
    let mut neg = Arg::new(id.clone())
        .long(strip_dashes(first))
        .action(ArgAction::SetTrue)
        .hide(o.hidden)
        .help(format!("Negates {}.", o.display()))
        .overrides_with(o.name);
    for alias in rest {
        neg = neg.visible_alias(strip_dashes(alias));
    }
    vec![arg.overrides_with(id), neg]
}

/// Rewrites click multi-character short options (`-ef`, `-ef=x`) of the command being parsed
/// into their long names, so clap can parse them. Stops at `--`.
pub fn rewrite_multi_char_shorts(args: Vec<OsString>) -> Vec<OsString> {
    let mut current = spec::find(&[]).expect("root");
    let mut out = Vec::with_capacity(args.len());
    let mut iter = args.into_iter();
    out.extend(iter.next());
    let mut passthrough = false;
    for arg in iter {
        let Some(s) = arg.to_str().filter(|_| !passthrough) else {
            out.push(arg);
            continue;
        };
        if s == "--" {
            passthrough = true;
            out.push(arg);
            continue;
        }
        // Groups only take flags, so a bare word at a group level is the next subcommand.
        if current.group {
            if let Some(sub) = current.subcommands.iter().find(|n| **n == s) {
                let mut path = current.path.to_vec();
                path.push(sub);
                current = spec::find(&path).expect("subcommand in table");
                out.push(arg);
                continue;
            }
        }
        let (name, value) = match s.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (s, None),
        };
        let long = current
            .options
            .iter()
            .find(|o| multi_char_shorts(o).any(|m| m == name))
            .and_then(|o| o.long.first());
        out.push(match (long, value) {
            (Some(long), Some(v)) => format!("{long}={v}").into(),
            (Some(long), None) => (*long).into(),
            (None, _) => arg,
        });
    }
    out
}

/// Multi-character shorts accepted for `path`, with the option name each maps to.
pub fn multi_char_short_aliases(path: &[&str]) -> Vec<(&'static str, &'static str)> {
    spec::find(path)
        .map(|c| {
            c.options
                .iter()
                .flat_map(|o| multi_char_shorts(o).map(move |m| (m, o.name)))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_tree_is_well_formed() {
        build().debug_assert();
    }

    #[test]
    fn top_level_commands_match_upstream() {
        let names: Vec<_> = build()
            .get_subcommands()
            .map(|c| c.get_name().to_owned())
            .collect();
        assert_eq!(
            names,
            [
                "init", "validate", "build", "local", "package", "deploy", "delete", "logs",
                "publish", "traces", "sync", "pipeline", "list", "docs", "remote"
            ]
        );
    }

    #[test]
    fn rewrites_multi_char_shorts_only_for_their_command() {
        let argv = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(
            rewrite_multi_char_shorts(argv(&["sam", "build", "-ef", "f.json", "-bi=img", "-u"])),
            argv(&[
                "sam",
                "build",
                "--container-env-var-file",
                "f.json",
                "--build-image=img",
                "-u"
            ])
        );
        // `-ef` is not an option of `deploy`: left for clap to reject.
        assert_eq!(
            rewrite_multi_char_shorts(argv(&["sam", "deploy", "-ef"])),
            argv(&["sam", "deploy", "-ef"])
        );
        assert_eq!(
            rewrite_multi_char_shorts(argv(&["sam", "build", "--", "-ef"])),
            argv(&["sam", "build", "--", "-ef"])
        );
    }
}
