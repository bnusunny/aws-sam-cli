//! The `sam` clap tree, built from the upstream command table in [`crate::spec`].
//!
//! Mapping from click to clap, per option:
//!
//! - long names: the first is the clap long, the rest are visible aliases (`--template`);
//! - one-character shorts are clap shorts; click's multi-character shorts (`-ef`, `-bi`) have
//!   no clap equivalent, so [`normalize_argv`] turns them into the long name
//!   before parsing (`-ef x` and `-ef=x`, as click accepts);
//! - upstream `OptionNargs` options take several tokens; [`normalize_argv`] groups them
//!   exactly as click does and the clap arg splits them on [`GREEDY_SEP`];
//! - boolean flags are `SetTrue`; a `--x/--no-x` pair is two args (`x`, `x/no`) that override
//!   each other, so the last one given wins, as in click;
//! - `multiple=True` is `Append`; other options may repeat, last value wins (click);
//! - the env var of a `multiple` option is split like click's (see [`splits_envvar`]);
//! - option values may start with `-` (click consumes the next token unconditionally);
//! - `required` (options and positionals) is not a clap requirement: samconfig can supply
//!   them, so the check runs after the samconfig merge ([`crate::params`]).
//!
//! Upstream: `samcli/cli/main.py`, `samcli/cli/command.py`, each command's click options.

use std::ffi::OsString;

use clap::builder::{BoolishValueParser, PossibleValuesParser};
use clap::{Arg, ArgAction, Command};

use crate::spec::{self, CommandSpec, Dflt, OptSpec, ValueType};

/// The clap id of every level's `-h` / `--help` flag.
pub const HELP: &str = "help";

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
        // `-h` / `--help` (samcli's `help_option_names`) is a plain flag: click parses the whole
        // level first (a bad option still fails), then its eager help callback prints
        // upstream's page ([`crate::help`]).
        .disable_help_flag(true)
        .arg(
            Arg::new(HELP)
                .short('h')
                .long("help")
                .action(ArgAction::SetTrue)
                .help("Show this message and exit."),
        )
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
        // The `<service> <event>` subcommands are data-driven (event-mapping.json): clap
        // passes the words through and `commands::local_generate_event` parses them as click.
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

/// click splits the env var of a `multiple` option into several values
/// (`ParamType.split_envvar_value`); clap's `.env()` cannot, so [`crate::params`] reads
/// those env vars itself.
pub fn splits_envvar(o: &OptSpec) -> bool {
    o.multiple && o.envvar.is_some()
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
    if let Some(env) = o.envvar.filter(|_| !splits_envvar(o)) {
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
        if o.nargs_greedy {
            arg = arg.value_delimiter(GREEDY_SEP);
        }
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
            // Resolved per run in `params::default_value`, not baked into the clap tree.
            Dflt::None | Dflt::Bool(_) | Dflt::Home(_) | Dflt::Map => arg,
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

/// Joins the tokens a greedy (`OptionNargs`) option took into one `--x=a\u{1f}b` token; the
/// clap arg splits them back with `value_delimiter`.
/// shortcut: a value containing U+001F would be split too; no real CLI value does.
pub const GREEDY_SEP: char = '\u{1f}';

/// The click option `token` names in `c`, and the value attached to it (`--x=v`, `-xv`).
fn lookup<'a>(
    c: &'static CommandSpec,
    token: &'a str,
) -> Option<(&'static OptSpec, Option<&'a str>)> {
    let (name, attached) = match token.split_once('=') {
        Some((n, v)) if n.starts_with("--") || multi_char_shorts_of(c).any(|m| m == n) => {
            (n, Some(v))
        }
        _ => (token, None),
    };
    let by_name = |n: &str| {
        c.options
            .iter()
            .find(|o| o.long.contains(&n) || o.short.contains(&n) || o.secondary.contains(&n))
    };
    if let Some(o) = by_name(name) {
        return Some((o, attached));
    }
    // `-tvalue`: a one-character short with its value attached (click's `_match_short_opt`).
    if !token.starts_with("--") && token.len() > 2 && token.is_char_boundary(2) {
        let (short, rest) = token.split_at(2);
        if let Some(o) = by_name(short).filter(|o| !o.flag) {
            return Some((o, Some(rest)));
        }
    }
    None
}

fn multi_char_shorts_of(c: &'static CommandSpec) -> impl Iterator<Item = &'static str> {
    c.options.iter().flat_map(multi_char_shorts)
}

/// Pre-parses `argv` the way click's `OptionParser` walks it, so clap sees click's token
/// boundaries:
///
/// - multi-character shorts (`-ef`, `-ef=x`) become their long name, which clap can parse;
/// - a greedy `OptionNargs` option (`--parameter-overrides A=1 B=2`) keeps its first value
///   unconditionally and then every token up to the next `-`-prefixed one, as upstream's
///   `parser_process` does; they are joined with [`GREEDY_SEP`] into one `--x=...` token;
/// - the value of any value-taking option is passed through untouched (`--docker-network -ef`
///   keeps `-ef` as the value).
///
/// Stops at `--`.
pub fn normalize_argv(args: Vec<OsString>) -> Vec<OsString> {
    let mut current = spec::find(&[]).expect("root");
    let mut out = Vec::with_capacity(args.len());
    let mut iter = args.into_iter().peekable();
    out.extend(iter.next());
    while let Some(arg) = iter.next() {
        let Some(s) = arg.to_str() else {
            out.push(arg);
            continue;
        };
        if s == "--" {
            out.push(arg);
            out.extend(iter);
            break;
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
        let Some((o, attached)) = s.starts_with('-').then(|| lookup(current, s)).flatten() else {
            out.push(arg);
            continue;
        };
        let spelled = s.split_once('=').map_or(s, |(n, _)| n);
        let long = o.long.first().copied();
        let renamed = |name: &str| -> String {
            match long {
                Some(l) if multi_char_shorts(o).any(|m| m == name) => l.to_owned(),
                _ => name.to_owned(),
            }
        };
        if o.flag {
            // `--flag=x` stays as given: clap rejects it, as click's parser does.
            out.push(match attached {
                Some(v) => format!("{}={v}", renamed(spelled)).into(),
                None => renamed(spelled).into(),
            });
            continue;
        }
        if !o.nargs_greedy {
            match attached {
                Some(v)
                    if spelled.starts_with("--") || multi_char_shorts(o).any(|m| m == spelled) =>
                {
                    out.push(format!("{}={v}", renamed(spelled)).into());
                }
                // `-tvalue` / `-t=value`: click's value is everything after `-t` (`=value`
                // included), where clap would drop the `=`.
                Some(v) => match long {
                    Some(l) => out.push(format!("{l}={v}").into()),
                    None => out.push(arg),
                },
                None => {
                    out.push(renamed(spelled).into());
                    out.extend(iter.next()); // the value, whatever it looks like
                }
            }
            continue;
        }
        let first = match attached {
            Some(v) => Some(v.to_owned()),
            None => iter.next().map(|v| v.to_string_lossy().into_owned()),
        };
        let Some(first) = first else {
            out.push(arg); // no value: clap reports it
            continue;
        };
        let mut values = vec![first];
        while let Some(next) = iter.next_if(|n| n.to_str().is_some_and(|n| !n.starts_with('-'))) {
            values.push(next.to_string_lossy().into_owned());
        }
        let name = long.unwrap_or(spelled);
        out.push(format!("{name}={}", values.join(&GREEDY_SEP.to_string())).into());
    }
    out
}

/// Each level a [`normalize_argv`]-ed `argv` walks through, with the first eager option given
/// at it (`"help"` for `-h` / `--help`; `"version"` / `"info"` at the root), as click's parser
/// sees the tokens: option values are skipped, and the walk stops at `--`.
pub fn eager_options(argv: &[OsString]) -> Vec<(&'static CommandSpec, Option<&'static str>)> {
    let mut levels = vec![(spec::find(&[]).expect("root"), None)];
    let mut iter = argv.iter().skip(1).filter_map(|a| a.to_str());
    while let Some(s) = iter.next() {
        if s == "--" {
            break;
        }
        let current = levels.last().expect("root level").0;
        if current.group {
            if let Some(sub) = current.subcommands.iter().find(|n| **n == s) {
                let mut path = current.path.to_vec();
                path.push(sub);
                levels.push((spec::find(&path).expect("subcommand in table"), None));
                continue;
            }
        }
        let found = match s {
            "-h" | "--help" => Some(HELP),
            "--version" if current.path.is_empty() => Some("version"),
            "--info" if current.path.is_empty() => Some("info"),
            _ => {
                if let Some((o, None)) = s.starts_with('-').then(|| lookup(current, s)).flatten() {
                    if !o.flag {
                        iter.next(); // the option's value, whatever it looks like
                    }
                }
                None
            }
        };
        let eager = &mut levels.last_mut().expect("root level").1;
        if eager.is_none() {
            *eager = found;
        }
    }
    levels
}

/// The command the words of `argv` select (the deepest group or leaf named), for error
/// rendering when clap rejects the line.
pub fn command_path(argv: &[OsString]) -> &'static CommandSpec {
    let mut current = spec::find(&[]).expect("root");
    for arg in argv.iter().skip(1) {
        let Some(s) = arg.to_str() else { continue };
        if s == "--" {
            break;
        }
        if let Some(sub) = current.subcommands.iter().find(|n| **n == s) {
            let mut path = current.path.to_vec();
            path.push(sub);
            current = spec::find(&path).expect("subcommand in table");
        }
    }
    current
}

/// click's `Usage:` line for `c` (`sam local invoke [OPTIONS] [FUNCTION_LOGICAL_ID]`).
pub fn click_usage(c: &CommandSpec) -> String {
    if c.path == ["local", "generate-event"] {
        // A dynamic click group under samcli's root formatter: the bold `Usage:` / program
        // escapes count toward the wrap width, so click breaks the line early.
        return "Usage: sam local generate-event [OPTIONS] COMMAND\n                                [ARGS]..."
            .into();
    }
    let prog = std::iter::once("sam")
        .chain(c.path.iter().copied())
        .collect::<Vec<_>>()
        .join(" ");
    let mut args = String::from("[OPTIONS]");
    if c.group {
        args += " COMMAND [ARGS]...";
    }
    for a in c.arguments {
        let name = a.name.to_uppercase();
        args += &match (a.required, a.many) {
            (true, false) => format!(" {name}"),
            (true, true) => format!(" {name}..."),
            (false, false) => format!(" [{name}]"),
            (false, true) => format!(" [{name}]..."),
        };
    }
    wrap_usage(&format!("Usage: {prog} "), &args)
}

/// click `HelpFormatter.write_usage` as samcli's formatter calls it: `textwrap` over the
/// arguments at width `max(COLUMNS - 5, 60)` (80 columns without a terminal), where the
/// first line's indent is the styled `Usage: <prog> ` prefix, whose 20 ANSI bytes count
/// towards the width (they are stripped on output).
pub(crate) fn wrap_usage(prefix: &str, args: &str) -> String {
    const ANSI: usize = 20;
    let cols = std::env::var("COLUMNS")
        .ok()
        .and_then(|c| c.parse::<usize>().ok())
        .unwrap_or(80);
    let width = cols.saturating_sub(5).clamp(60, 140);
    let indent_len = prefix.chars().count();
    let mut chunks: Vec<String> = Vec::new();
    for (i, w) in args.split(' ').enumerate() {
        if i > 0 {
            chunks.push(" ".into());
        }
        chunks.push(w.to_owned());
    }
    chunks.reverse();
    let mut lines: Vec<String> = Vec::new();
    while !chunks.is_empty() {
        let (indent, indent_w) = if lines.is_empty() {
            (prefix.to_owned(), indent_len + ANSI)
        } else {
            (" ".repeat(indent_len), indent_len)
        };
        let avail = width.saturating_sub(indent_w);
        if !lines.is_empty() && chunks.last().is_some_and(|c| c.trim().is_empty()) {
            chunks.pop();
        }
        let mut cur: Vec<String> = Vec::new();
        let mut cur_len = 0;
        while let Some(c) = chunks.last() {
            let l = c.chars().count();
            if cur_len + l > avail {
                break;
            }
            cur_len += l;
            cur.push(chunks.pop().expect("non-empty"));
        }
        if let Some(c) = chunks.last_mut() {
            if c.chars().count() > avail {
                // `_handle_long_word` (break_long_words=True).
                let take = if avail < 1 {
                    1
                } else {
                    avail.saturating_sub(cur_len)
                };
                let head: String = c.chars().take(take).collect();
                *c = c.chars().skip(take).collect();
                if !head.is_empty() {
                    cur.push(head);
                }
            }
        }
        if cur.last().is_some_and(|c| c.trim().is_empty()) {
            cur.pop();
        }
        if !cur.is_empty() {
            lines.push(format!("{indent}{}", cur.concat()));
        }
    }
    lines.join("\n")
}

/// click's `UsageError.show` output for `message` raised with a context (samcli's formatter
/// starts it with a blank line; the `sam list` leaves are plain `click.command`s and do not).
pub fn click_usage_error(c: &CommandSpec, message: &str) -> String {
    let cmd = std::iter::once("sam")
        .chain(c.path.iter().copied())
        .collect::<Vec<_>>()
        .join(" ");
    let lead = if c.path.first() == Some(&"list") {
        ""
    } else {
        "\n"
    };
    // `click_usage` already wraps as samcli's formatter does (`wrap_usage`).
    let usage = click_usage(c);
    format!("{lead}{usage}\nTry '{cmd} -h' for help.\n\nError: {message}\n")
}

/// click's wording for a clap parse error, as `UsageError.show` prints it; `None` for
/// errors that are not usage errors (help, version) or have no click counterpart.
pub fn click_parse_error(c: &'static CommandSpec, e: &clap::Error) -> Option<String> {
    use clap::error::{ContextKind, ContextValue, ErrorKind};
    let ctx = |k| match e.get(k) {
        Some(ContextValue::String(s)) => Some(s.as_str()),
        _ => None,
    };
    let opt_of = |arg: &str| {
        let name = arg.split(' ').next().unwrap_or(arg);
        c.options
            .iter()
            .find(|o| o.long.contains(&name) || o.short.contains(&name))
    };
    let message = match e.kind() {
        ErrorKind::UnknownArgument => {
            let arg = ctx(ContextKind::InvalidArg)?;
            if arg.starts_with('-') {
                format!("No such option: {}", arg.split('=').next().unwrap_or(arg))
            } else {
                format!("Got unexpected extra argument ({arg})")
            }
        }
        // `--flag=x` (BadOptionUsage): samcli shows it without the usage block.
        ErrorKind::TooManyValues => {
            let arg = ctx(ContextKind::InvalidArg)?;
            return Some(format!("Error: Option '{arg}' does not take a value.\n"));
        }
        ErrorKind::InvalidSubcommand => {
            format!(
                "No such command '{}'.",
                ctx(ContextKind::InvalidSubcommand)?
            )
        }
        ErrorKind::InvalidValue | ErrorKind::ValueValidation => {
            let o = opt_of(ctx(ContextKind::InvalidArg)?)?;
            let value = ctx(ContextKind::InvalidValue).unwrap_or("");
            if value.is_empty() && e.kind() == ErrorKind::InvalidValue {
                // BadOptionUsage: samcli shows it without the usage block.
                return Some(format!(
                    "Error: Option '{}' requires an argument.\n",
                    o.display()
                ));
            }
            let why = match o.ty {
                ValueType::Integer => format!("'{value}' is not a valid integer."),
                ValueType::Choice { choices, .. } => {
                    let list: Vec<String> = choices.iter().map(|c| format!("'{c}'")).collect();
                    format!("'{value}' is not one of {}.", list.join(", "))
                }
                _ => return None,
            };
            format!("Invalid value for {}: {why}", o.error_hint())
        }
        _ => return None,
    };
    Some(click_usage_error(c, &message))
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
            normalize_argv(argv(&["sam", "build", "-ef", "f.json", "-bi=img", "-u"])),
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
            normalize_argv(argv(&["sam", "deploy", "-ef"])),
            argv(&["sam", "deploy", "-ef"])
        );
        assert_eq!(
            normalize_argv(argv(&["sam", "build", "--", "-ef"])),
            argv(&["sam", "build", "--", "-ef"])
        );
    }
}
