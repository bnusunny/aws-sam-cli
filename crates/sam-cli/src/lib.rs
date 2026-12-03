//! The `sam` command-line interface: the upstream command table, the clap tree built from
//! it, samconfig precedence, and dispatch.

pub mod cli;
pub mod commands;
pub mod cookiecutter;
pub mod help;
mod log_redact;
pub mod params;
pub mod parity;
pub mod spec;
mod spec_data;

use std::ffi::OsString;

use clap::ArgMatches;
use sam_common::telemetry;

use params::{ParamsError, ResolveOptions};

/// Parsed command line: the leaf's spec and its clap matches (with the whole command, for
/// error rendering), or a group / root invocation.
// One value per run; boxing the leaf's clap command would buy nothing.
#[allow(clippy::large_enum_variant)]
pub enum Parsed {
    Leaf {
        spec: &'static spec::CommandSpec,
        command: clap::Command,
        matches: ArgMatches,
    },
    /// A group invoked without a subcommand: upstream prints its help and exits 0.
    Group(&'static spec::CommandSpec),
    /// `-h` / `--help` at this level: upstream's help page, exit 0.
    Help(&'static spec::CommandSpec),
    Version,
    Info,
}

/// Parses `argv` (including the binary name) against the full tree.
pub fn parse(argv: Vec<OsString>) -> Result<(Parsed, ArgMatches), clap::Error> {
    let argv = cli::normalize_argv(argv);
    let mut root = cli::build();
    let matches = match root.try_get_matches_from_mut(argv.clone()) {
        Ok(m) => m,
        Err(e) => {
            return match help_over_error(&argv, &e) {
                Some(p) => Ok((p, ArgMatches::default())),
                None => Err(e),
            }
        }
    };
    // The root's eager options (`--version`, `--info`, `--help`): the first one given wins.
    let first = ["version", "info", cli::HELP]
        .into_iter()
        .filter(|id| matches.get_flag(id))
        .min_by_key(|id| matches.index_of(id));
    match first {
        Some("version") => return Ok((Parsed::Version, matches)),
        Some("info") => return Ok((Parsed::Info, matches)),
        _ => {}
    }
    let mut cmd = root;
    let mut m = &matches;
    let mut path: Vec<&'static str> = Vec::new();
    loop {
        let node = spec::find(&path).expect("path in table");
        if m.get_flag(cli::HELP) {
            return Ok((Parsed::Help(node), matches.clone()));
        }
        if node.is_leaf() {
            return Ok((
                Parsed::Leaf {
                    spec: node,
                    command: cmd,
                    matches: m.clone(),
                },
                matches.clone(),
            ));
        }
        let Some((name, sub)) = m.subcommand() else {
            return Ok((Parsed::Group(node), matches.clone()));
        };
        let name = *node
            .subcommands
            .iter()
            .find(|s| **s == name)
            .expect("clap only matches known subcommands");
        path.push(name);
        cmd = cmd
            .find_subcommand(name)
            .expect("subcommand in tree")
            .clone();
        m = sub;
    }
}

/// click runs eager callbacks (`--help`, and `--version` / `--info` at the root) after a level
/// is parsed but before its values are converted and before the extra-arguments check, so the
/// eager option wins over a bad value (`init --runtime bogus --help`) or an extra positional
/// (`local invoke a b --help`). Errors click raises while parsing still win: an unknown option,
/// a missing option value, or a value given to a flag (`--cached=x`).
/// shortcut: assumes the error is at the deepest level named; a bad value on a group option
/// with `--help` only on its subcommand would print help where click fails (no group option
/// takes a checked value today).
fn help_over_error(argv: &[OsString], e: &clap::Error) -> Option<Parsed> {
    use clap::error::{ContextKind, ContextValue, ErrorKind};
    let ctx = |k| match e.get(k) {
        Some(ContextValue::String(s)) => Some(s.as_str()),
        _ => None,
    };
    // A value given to a flag (`--cached=x`) is click's "does not take a value", a parse error.
    let flag = || {
        let arg = ctx(ContextKind::InvalidArg).unwrap_or("");
        let name = arg.split([' ', '=']).next().unwrap_or(arg);
        cli::command_path(argv)
            .options
            .iter()
            .any(|o| o.flag && (o.long.contains(&name) || o.short.contains(&name)))
    };
    let converts = match e.kind() {
        // An empty value is clap's "requires an argument" (click's BadOptionUsage).
        ErrorKind::InvalidValue => {
            ctx(ContextKind::InvalidValue).is_some_and(|v| !v.is_empty()) && !flag()
        }
        ErrorKind::ValueValidation => !flag(),
        ErrorKind::UnknownArgument => {
            ctx(ContextKind::InvalidArg).is_some_and(|a| !a.starts_with('-'))
        }
        _ => false,
    };
    if !converts {
        return None;
    }
    let (node, eager) = cli::eager_options(&cli::normalize_argv(argv.to_vec()))
        .into_iter()
        .find_map(|(node, eager)| Some((node, eager?)))?;
    Some(match eager {
        "version" => Parsed::Version,
        "info" => Parsed::Info,
        _ => Parsed::Help(node),
    })
}

/// Runs the CLI and returns the process exit code.
pub async fn run(argv: Vec<OsString>) -> i32 {
    // `sam docs` builds its click command from argv (`DocsSubCommand`), not a fixed tree.
    if argv.get(1).is_some_and(|a| a == "docs") {
        return commands::docs::run_argv(&argv);
    }
    let selected = cli::command_path(&argv);
    let (parsed, root_matches) = match parse(argv) {
        Ok(p) => p,
        Err(e) => {
            if e.kind() == clap::error::ErrorKind::InvalidSubcommand && selected.path.is_empty() {
                // The root `BaseCommand.get_command` logs through the root logger
                // (`%(asctime)s %(message)s`) before click's usage error; sub-groups such as
                // `sam local` are plain click groups and log nothing.
                // shortcut: the time is UTC; Python's asctime is local time (same on UTC hosts).
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_micros() as i64)
                    .unwrap_or_default();
                if let Some(clap::error::ContextValue::String(name)) =
                    e.get(clap::error::ContextKind::InvalidSubcommand)
                {
                    eprintln!(
                        "{} Command {name} not available",
                        sam_deploy::deployer::strftime(now)
                    );
                }
            }
            match cli::click_parse_error(selected, &e) {
                Some(text) => eprint!("{text}"),
                None => {
                    let _ = e.print();
                }
            }
            return e.exit_code();
        }
    };
    let (spec, command, matches) = match parsed {
        Parsed::Version => {
            // click's `version_option`: `%(prog)s, version %(version)s` with the upstream
            // release whose surface this port matches (`sam --info` names the port).
            println!("SAM CLI, version {}", spec::UPSTREAM_VERSION);
            return 0;
        }
        Parsed::Info => {
            print_info();
            return 0;
        }
        // click's `no_args_is_help` and the help callback print the same page.
        Parsed::Group(node) | Parsed::Help(node) => {
            help::print(node.path, None);
            return 0;
        }
        Parsed::Leaf {
            spec,
            command,
            matches,
        } => (spec, command, matches),
    };

    let opts = ResolveOptions::default();
    let inv = match params::resolve(&command, spec, &matches, &opts) {
        Ok(inv) => inv,
        Err(ParamsError::Usage(e)) => {
            let text = e.to_string();
            let msg = text.trim_end().trim_start_matches("error: ");
            eprint!("{}", cli::click_usage_error(spec, msg));
            return e.exit_code();
        }
        Err(ParamsError::Config(e)) => {
            eprintln!("Error: {e}");
            return e.exit_code();
        }
        Err(ParamsError::Constraint(msg)) => {
            eprintln!("Error: {msg}");
            return 2;
        }
    };
    // shortcut: generate-event parses its own words, so its `--debug` is found by spelling
    // (a `--debug` given as another option's value also turns logging on).
    let event_debug =
        inv.spec.path == ["local", "generate-event"] && inv.external.iter().any(|w| w == "--debug");
    init_logging(root_matches.get_flag("debug") || inv.flag("debug") || event_debug);

    // The `--profile` callback (`Context._refresh_session`): botocore raises
    // `ProfileNotFound` for an explicit profile that no config or credentials file defines,
    // and samcli reports it as `AWSServiceClientError` (exit 1) before the command runs.
    if let Some(p) = inv.str("profile") {
        if !params::profile_exists(p) {
            eprintln!("Error: The config profile ({p}) could not be found");
            return 1;
        }
    }

    let result = match params::save_params(&inv, &opts.config_dir) {
        Ok(()) => commands::run(&inv).await,
        Err(e) => Err(e.into()),
    };
    let code = match result {
        Ok(()) => 0,
        Err(commands::CmdError::Sam(e)) => {
            eprintln!("Error: {e}");
            e.exit_code()
        }
        Err(commands::CmdError::Usage(msg)) => {
            eprint!("{}", cli::click_usage_error(spec, &msg));
            2
        }
        Err(commands::CmdError::Exit(code)) => code,
    };
    telemetry::emit(&telemetry::CommandRun {
        command: spec.path.join(" "),
        exit_code: code,
    });
    code
}

fn init_logging(debug: bool) {
    // Upstream logs samcli and aws_lambda_builders at INFO as bare messages on stderr
    // (`Building codeuri: ...`, ` Running PythonPipBuilder:CopySource`); `--debug` adds
    // DEBUG with a timestamp.
    // Never print AWS secrets, whatever `--debug` / `SAM_LOG` enable (see `log_redact`).
    let sam_log = std::env::var("SAM_LOG").ok();
    let filter = log_redact::filter(debug, sam_log.as_deref());
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(log_redact::Redacting(std::io::stderr))
        .with_target(false)
        .with_level(false)
        .with_ansi(false);
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    let _ = if debug {
        builder.finish().with(log_redact::Cap).try_init()
    } else {
        builder
            .without_time()
            .finish()
            .with(log_redact::Cap)
            .try_init()
    };
}

/// `sam --info`: same keys as upstream (`version`, `system`, `additional_dependencies`,
/// `available_beta_feature_env_vars`).
fn print_info() {
    let info = serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "system": {
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "upstream_compatibility": spec::UPSTREAM_VERSION,
        },
        // shortcut: upstream probes the container engine, CDK and Terraform here; those
        // probes land with sam-local / the hook packages.
        "additional_dependencies": {},
        "available_beta_feature_env_vars": [
            "SAM_CLI_BETA_FEATURES",
            "SAM_CLI_BETA_BUILD_PERFORMANCE",
            "SAM_CLI_BETA_TERRAFORM_SUPPORT",
            "SAM_CLI_BETA_PACKAGE_PERFORMANCE",
            "SAM_CLI_BETA_UV_PACKAGE_MANAGER"
        ],
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&info).expect("static JSON serialises")
    );
}
