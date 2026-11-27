//! Parameter resolution for one leaf command: command line > env var > samconfig (command
//! section) > samconfig (`global`) > upstream default, then the `required` check and
//! `--save-params`.
//!
//! Upstream injects the samconfig section into click's `default_map` from an eager hidden
//! option (`samcli/cli/cli_config_file.py`), and click's `consume_value` gives the order
//! command line, env var, default map, default. This module reproduces that per option,
//! including click's type conversion of default-map values and the `multiple` scalar-to-list
//! rule (`handle_parse_options`).

use std::path::{Path, PathBuf};

use clap::error::ErrorKind;
use clap::parser::ValueSource;
use clap::ArgMatches;
use serde_json::{Map, Value};

use sam_common::samconfig::{self, SamConfig, DEFAULT_CONFIG_FILE_NAME, PARAMETERS_SECTION};
use sam_common::Error;

use crate::spec::{CommandSpec, Constraint, Dflt, OptSpec, ValueType};

/// Where a parameter's value came from (click `ParameterSource`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    CommandLine,
    Environment,
    ConfigFile,
    Default,
}

/// One resolved option.
#[derive(Debug, Clone)]
pub struct Param {
    pub spec: &'static OptSpec,
    /// `Null` when unset; booleans, integers, strings, or arrays for `multiple` options.
    /// samcli custom types (`list,object,string`) keep whatever samconfig held.
    pub value: Value,
    pub source: Source,
}

/// A parsed, merged invocation of one leaf command.
#[derive(Debug, Clone)]
pub struct Invocation {
    pub spec: &'static CommandSpec,
    pub params: Vec<Param>,
    /// Positional arguments by name.
    pub arguments: Map<String, Value>,
    /// Raw `<service> <event> ...` words of `local generate-event`.
    pub external: Vec<String>,
    /// The samconfig file the defaults came from, when one was read.
    pub config_file: Option<PathBuf>,
    /// Options given on the command line, in the order they first appear (click's
    /// `invocation_order`, which `--save-params` writes keys in).
    pub cli_order: Vec<&'static str>,
}

/// Failure while resolving parameters.
#[derive(Debug)]
pub enum ParamsError {
    /// A usage error, reported like click's (`Missing option`, `Invalid value`), exit 2.
    Usage(clap::Error),
    /// The config file could not be read (`ConfigException`), exit 1.
    Config(Error),
    /// A samcli option-class check failed (`ContainerOptions`, `ClickMutex`): a
    /// `click.UsageError` raised without a context, so click prints only `Error: <msg>`.
    Constraint(String),
}

impl From<Error> for ParamsError {
    fn from(e: Error) -> Self {
        ParamsError::Config(e)
    }
}

/// Options for [`resolve`].
#[derive(Debug, Clone)]
pub struct ResolveOptions {
    /// Directory relative paths and default samconfig discovery start from (upstream: CWD).
    pub config_dir: PathBuf,
    /// Read samconfig at all (off for the parity harness's default probe).
    pub use_config: bool,
    /// Run the `required` check.
    pub check_required: bool,
    /// Run the option-class checks ([`Constraint`]); off for the parity harness, which
    /// probes each option alone.
    pub check_constraints: bool,
}

impl Default for ResolveOptions {
    fn default() -> Self {
        Self {
            config_dir: std::env::current_dir().unwrap_or_default(),
            use_config: true,
            check_required: true,
            check_constraints: true,
        }
    }
}

impl Invocation {
    pub fn param(&self, name: &str) -> Option<&Param> {
        self.params.iter().find(|p| p.spec.name == name)
    }

    pub fn get(&self, name: &str) -> &Value {
        self.param(name).map(|p| &p.value).unwrap_or(&Value::Null)
    }

    pub fn flag(&self, name: &str) -> bool {
        self.get(name).as_bool().unwrap_or(false)
    }

    pub fn str(&self, name: &str) -> Option<&str> {
        self.get(name).as_str()
    }

    /// `config_env`, defaulting like upstream.
    pub fn config_env(&self) -> &str {
        self.str("config_env").unwrap_or(samconfig::DEFAULT_ENV)
    }
}

/// Resolves every option of `spec` from its clap matches plus samconfig.
pub fn resolve(
    cmd: &clap::Command,
    spec: &'static CommandSpec,
    m: &ArgMatches,
    opts: &ResolveOptions,
) -> Result<Invocation, ParamsError> {
    if opts.check_constraints {
        check_constraints(spec, m)?;
    }
    let (config, config_file) = if opts.use_config && spec.option("config_file").is_some() {
        load_config(spec, m, &opts.config_dir)?
    } else {
        (Map::new(), None)
    };

    let mut params = Vec::with_capacity(spec.options.len());
    for o in spec.options {
        let given = match from_matches(o, m) {
            Some(p) => Some(p),
            None => from_split_envvar(o).map_err(|msg| usage(cmd, ErrorKind::InvalidValue, msg))?,
        };
        let param = match given {
            Some(p) => p,
            None => match config_value(o, &config) {
                Some(v) => Param {
                    spec: o,
                    value: coerce(o, v).map_err(|msg| usage(cmd, ErrorKind::InvalidValue, msg))?,
                    source: Source::ConfigFile,
                },
                None => Param {
                    spec: o,
                    value: default_value(o, m),
                    source: Source::Default,
                },
            },
        };
        params.push(param);
    }

    let mut arguments = Map::new();
    for a in spec.arguments {
        let given: Vec<Value> = m
            .get_many::<String>(a.name)
            .into_iter()
            .flatten()
            .map(|s| Value::String(s.clone()))
            .collect();
        let value = match (given.is_empty(), config.get(a.name)) {
            (false, _) if a.many => Value::Array(given),
            (false, _) => given.into_iter().last().unwrap_or(Value::Null),
            // click's default_map also feeds arguments (`resource_logical_id = "foo"`).
            (true, Some(v)) if a.many => match v {
                Value::Array(_) => v.clone(),
                other => Value::Array(vec![other.clone()]),
            },
            (true, Some(v)) => v.clone(),
            (true, None) if a.many => Value::Array(Vec::new()),
            (true, None) => Value::Null,
        };
        arguments.insert(a.name.to_owned(), value);
    }

    if opts.check_required {
        if let Some(first) = missing_required(&params).first() {
            return Err(usage(
                cmd,
                ErrorKind::MissingRequiredArgument,
                format!("Missing option '{first}'."),
            ));
        }
        if let Some(first) = missing_required_arguments(spec, &arguments).first() {
            return Err(usage(
                cmd,
                ErrorKind::MissingRequiredArgument,
                format!("Missing argument '{first}'."),
            ));
        }
    }
    let external = match m.subcommand() {
        Some((name, sub)) => std::iter::once(name.to_owned())
            .chain(
                sub.get_many::<std::ffi::OsString>("")
                    .into_iter()
                    .flatten()
                    .map(|s| s.to_string_lossy().into_owned()),
            )
            .collect(),
        None => Vec::new(),
    };

    let mut cli_order: Vec<(usize, &'static str)> = spec
        .options
        .iter()
        .filter_map(|o| Some((first_cli_index(o, m)?, o.name)))
        .collect();
    cli_order.sort_by_key(|(i, _)| *i);

    Ok(Invocation {
        spec,
        params,
        arguments,
        external,
        config_file,
        cli_order: cli_order.into_iter().map(|(_, n)| n).collect(),
    })
}

/// Whether click's parser `opts` would hold `name`: given on the command line, either half
/// of a flag pair included.
fn on_command_line(spec: &CommandSpec, m: &ArgMatches, name: &str) -> bool {
    let cli = |id: &str| {
        m.try_get_raw(id).is_ok_and(|v| v.is_some())
            && m.value_source(id) == Some(ValueSource::CommandLine)
    };
    if spec.arguments.iter().any(|a| a.name == name) {
        return cli(name);
    }
    spec.option(name)
        .is_some_and(|o| cli(o.name) || (!o.secondary.is_empty() && cli(&o.secondary_id())))
}

/// Index of the first command-line occurrence of `o` (either half of a flag pair).
fn first_cli_index(o: &OptSpec, m: &ArgMatches) -> Option<usize> {
    let neg = (!o.secondary.is_empty()).then(|| o.secondary_id());
    [Some(o.name.to_owned()), neg]
        .into_iter()
        .flatten()
        .filter(|id| m.value_source(id) == Some(ValueSource::CommandLine))
        .filter_map(|id| m.index_of(&id))
        .min()
}

/// `ContainerOptions` / `ClickMutex` `handle_parse_result`, in option order.
fn check_constraints(spec: &CommandSpec, m: &ArgMatches) -> Result<(), ParamsError> {
    let flag_name = |n: &str| format!("--{}", n.replace('_', "-"));
    // click processes parameters in command-line order, so the first offender reports.
    let index = |o: &OptSpec| first_cli_index(o, m);
    let mut given: Vec<(usize, &OptSpec)> = spec
        .options
        .iter()
        .filter(|o| !matches!(o.constraint, Constraint::None))
        .filter_map(|o| Some((index(o)?, o)))
        .collect();
    given.sort_by_key(|(i, _)| *i);
    for (_, o) in given {
        match o.constraint {
            Constraint::None => {}
            Constraint::NeedsUseContainer => {
                if !on_command_line(spec, m, "use_container") {
                    return Err(ParamsError::Constraint(format!(
                        "Missing required parameter, need the --use-container flag in order to use {} flag.",
                        flag_name(o.name)
                    )));
                }
            }
            Constraint::Mutex {
                required,
                required_hint,
                incompatible,
                incompatible_hint,
            } => {
                if let Some(other) = incompatible.iter().find(|i| on_command_line(spec, m, i)) {
                    return Err(ParamsError::Constraint(format!(
                        "You must not provide both the {} and {} parameters.\n{incompatible_hint}",
                        flag_name(o.name),
                        flag_name(other)
                    )));
                }
                let satisfied = required
                    .iter()
                    .any(|combo| combo.iter().all(|r| on_command_line(spec, m, r)));
                if !required.is_empty() && !satisfied {
                    let mut msg = format!(
                        "Missing required parameters, with {} set.\nMust provide one of the following required parameter combinations:\n",
                        flag_name(o.name)
                    );
                    for combo in required {
                        let names: Vec<String> = combo.iter().map(|r| flag_name(r)).collect();
                        msg += &format!("\t{}\n", names.join(", "));
                    }
                    msg += required_hint;
                    return Err(ParamsError::Constraint(msg));
                }
            }
        }
    }
    Ok(())
}

/// Display names (`--stack-name`) of required options left unset.
pub fn missing_required(params: &[Param]) -> Vec<&'static str> {
    params
        .iter()
        .filter(|p| p.spec.required && is_unset(&p.value))
        .map(|p| p.spec.display())
        .collect()
}

/// Names (`CALLBACK_ID`) of required positional arguments left unset.
pub fn missing_required_arguments(
    spec: &CommandSpec,
    arguments: &Map<String, Value>,
) -> Vec<String> {
    spec.arguments
        .iter()
        .filter(|a| a.required && arguments.get(a.name).is_none_or(is_unset))
        .map(|a| a.name.to_uppercase())
        .collect()
}

/// The samconfig value for `o`: its own key, else a key named after one of its long
/// aliases (`template = ...` for `--template-file/--template`, as upstream's
/// `get_or_default_template_file_name` reads it).
fn config_value<'a>(o: &OptSpec, config: &'a Map<String, Value>) -> Option<&'a Value> {
    config.get(o.name).or_else(|| {
        o.long
            .iter()
            .skip(1)
            .find_map(|l| config.get(&l.trim_start_matches('-').replace('-', "_")))
    })
}

fn is_unset(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Array(a) => a.is_empty(),
        _ => false,
    }
}

/// A click-worded usage error; `lib.rs` prints it inside click's usage frame.
fn usage(_cmd: &clap::Command, kind: ErrorKind, msg: String) -> ParamsError {
    ParamsError::Usage(clap::Error::raw(kind, msg))
}

fn explicit(src: Option<ValueSource>) -> bool {
    matches!(
        src,
        Some(ValueSource::CommandLine) | Some(ValueSource::EnvVariable)
    )
}

fn source_of(src: Option<ValueSource>) -> Source {
    match src {
        Some(ValueSource::CommandLine) => Source::CommandLine,
        Some(ValueSource::EnvVariable) => Source::Environment,
        _ => Source::Default,
    }
}

/// The value the user gave on the command line or through an env var, if any.
fn from_matches(o: &'static OptSpec, m: &ArgMatches) -> Option<Param> {
    let src = m.value_source(o.name);
    if o.flag {
        let neg_id = o.secondary_id();
        let neg_src = if o.secondary.is_empty() {
            None
        } else {
            m.value_source(&neg_id)
        };
        let pos = explicit(src).then(|| m.index_of(o.name).unwrap_or(0));
        let neg =
            (neg_src == Some(ValueSource::CommandLine)).then(|| m.index_of(&neg_id).unwrap_or(0));
        let (value, source) = match (pos, neg) {
            (None, None) => return None,
            (Some(p), Some(n)) if n > p => (false, Source::CommandLine),
            (None, Some(_)) => (false, Source::CommandLine),
            _ if src == Some(ValueSource::EnvVariable) => (m.get_flag(o.name), Source::Environment),
            _ => (o.flag_sets, Source::CommandLine),
        };
        return Some(Param {
            spec: o,
            value: Value::Bool(value),
            source,
        });
    }
    if !explicit(src) {
        return None;
    }
    Some(Param {
        spec: o,
        value: matched_value(o, m),
        source: source_of(src),
    })
}

/// The env var of a `multiple` option, split like click's `value_from_envvar`: on
/// whitespace, or on `os.pathsep` for path types (`click.Path.envvar_list_splitter`). An
/// empty value counts as unset (`resolve_envvar_value`).
fn from_split_envvar(o: &'static OptSpec) -> Result<Option<Param>, String> {
    if !crate::cli::splits_envvar(o) {
        return Ok(None);
    }
    let Some(raw) = o
        .envvar
        .and_then(|e| std::env::var(e).ok())
        .filter(|v| !v.is_empty())
    else {
        return Ok(None);
    };
    let parts: Vec<Value> = match o.ty {
        ValueType::Path | ValueType::Directory | ValueType::Filename => {
            let sep = if cfg!(windows) { ';' } else { ':' };
            raw.split(sep)
                .filter(|s| !s.is_empty())
                .map(Value::from)
                .collect()
        }
        _ => raw.split_whitespace().map(Value::from).collect(),
    };
    Ok(Some(Param {
        spec: o,
        value: coerce(o, &Value::Array(parts))?,
        source: Source::Environment,
    }))
}

/// Typed value(s) clap holds for a non-flag option (explicit or default).
fn matched_value(o: &OptSpec, m: &ArgMatches) -> Value {
    let one = |s: &str| -> Value {
        match o.ty {
            ValueType::Choice {
                choices,
                case_sensitive: false,
            } => Value::String(canonical_choice(choices, s).unwrap_or(s).to_owned()),
            _ => Value::String(s.to_owned()),
        }
    };
    if matches!(o.ty, ValueType::Integer) {
        let ints: Vec<Value> = m
            .get_many::<i64>(o.name)
            .into_iter()
            .flatten()
            .map(|i| Value::from(*i))
            .collect();
        return if o.multiple {
            Value::Array(ints)
        } else {
            ints.into_iter().last().unwrap_or(Value::Null)
        };
    }
    let strs: Vec<Value> = m
        .get_many::<String>(o.name)
        .into_iter()
        .flatten()
        .map(|s| one(s))
        .collect();
    // A greedy option's tokens are one value (click passes the tuple to the type).
    if o.multiple || (o.nargs_greedy && !strs.is_empty()) {
        Value::Array(strs)
    } else {
        strs.into_iter().last().unwrap_or(Value::Null)
    }
}

fn default_value(o: &OptSpec, m: &ArgMatches) -> Value {
    if o.flag {
        return match o.default {
            Dflt::Bool(b) => Value::Bool(b),
            _ => Value::Null,
        };
    }
    match o.default {
        // click gives `()` for an unset `multiple=True` option.
        Dflt::None if o.multiple => Value::Array(Vec::new()),
        Dflt::None => Value::Null,
        Dflt::Home(rel) => Value::String(Dflt::home_path(rel)),
        Dflt::Map => Value::Object(Map::new()),
        // A list default on a single-value option (`sync --capabilities`) stays a list.
        Dflt::List(l) if !o.multiple => Value::Array(l.iter().map(|s| Value::from(*s)).collect()),
        _ => matched_value(o, m),
    }
}

fn canonical_choice(choices: &'static [&'static str], s: &str) -> Option<&'static str> {
    choices.iter().copied().find(|c| c.eq_ignore_ascii_case(s))
}

/// click type conversion of a samconfig (default_map) value.
fn coerce(o: &OptSpec, v: &Value) -> Result<Value, String> {
    if o.multiple {
        let items = match v {
            Value::Array(a) => a.clone(),
            other => vec![other.clone()],
        };
        return items
            .iter()
            .map(|i| coerce_one(o, i))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array);
    }
    coerce_one(o, v)
}

fn coerce_one(o: &OptSpec, v: &Value) -> Result<Value, String> {
    let invalid = |what: String| format!("Invalid value for {}: {what}", o.error_hint());
    let text = |v: &Value| match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    if o.flag {
        return match v {
            Value::Bool(b) => Ok(Value::Bool(*b)),
            Value::Number(n) if n.as_i64() == Some(0) || n.as_i64() == Some(1) => {
                Ok(Value::Bool(n.as_i64() == Some(1)))
            }
            Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "t" | "yes" | "y" | "on" => Ok(Value::Bool(true)),
                "0" | "false" | "f" | "no" | "n" | "off" => Ok(Value::Bool(false)),
                _ => Err(invalid(format!("'{s}' is not a valid boolean."))),
            },
            other => Err(invalid(format!("{other} is not a valid boolean."))),
        };
    }
    match o.ty {
        ValueType::Integer => match v {
            Value::Number(n) if n.is_i64() => Ok(v.clone()),
            Value::String(s) => s
                .trim()
                .parse::<i64>()
                .map(Value::from)
                .map_err(|_| invalid(format!("'{s}' is not a valid integer."))),
            other => Err(invalid(format!("{other} is not a valid integer."))),
        },
        ValueType::Choice {
            choices,
            case_sensitive,
        } => {
            let s = text(v);
            let found = if case_sensitive {
                choices.iter().copied().find(|c| *c == s)
            } else {
                canonical_choice(choices, &s)
            };
            found.map(|c| Value::String(c.to_owned())).ok_or_else(|| {
                let list: Vec<String> = choices.iter().map(|c| format!("'{c}'")).collect();
                invalid(format!("'{s}' is not one of {}.", list.join(", ")))
            })
        }
        // samcli custom types parse lists/tables themselves; keep the structure.
        ValueType::Custom(_) => Ok(v.clone()),
        // shortcut: click would `str()` a TOML array given to a plain text option; arrays are
        // kept as-is so commands can accept both spellings (capabilities, tags, ...).
        _ => Ok(match v {
            Value::Array(_) | Value::Object(_) => v.clone(),
            other => Value::String(text(other)),
        }),
    }
}

/// `configuration_callback` + `ConfigProvider`: find, read and select the samconfig section.
fn load_config(
    spec: &CommandSpec,
    m: &ArgMatches,
    config_dir: &Path,
) -> Result<(Map<String, Value>, Option<PathBuf>), Error> {
    let env = m
        .get_one::<String>("config_env")
        .cloned()
        .unwrap_or_else(|| samconfig::DEFAULT_ENV.to_owned());
    let explicit_file = m.value_source("config_file") == Some(ValueSource::CommandLine);
    let config_file = match m.get_one::<String>("config_file") {
        Some(f) if explicit_file => f.clone(),
        _ => samconfig::get_default_file(config_dir),
    };
    let path = config_dir.join(&config_file);
    if config_file != DEFAULT_CONFIG_FILE_NAME && !(path.is_file() || is_fifo(&path)) {
        return Err(Error::User(format!(
            "Config file {config_file} does not exist or could not be read!"
        )));
    }
    let dir = path.parent().unwrap_or(config_dir);
    let name = path.file_name().and_then(|f| f.to_str());
    // Upstream builds `SamConfig` (which reads and checks the file) before the `try` that
    // adds "Error reading configuration: ", so its errors print as they are.
    let config = SamConfig::new(dir, name).map_err(|e| match e {
        Error::Config { message, .. } => Error::User(message),
        e => Error::User(format!("Error reading configuration: {e}")),
    })?;
    if !config.exists() {
        tracing::debug!("Config file '{}' does not exist", config.path().display());
        return Ok((Map::new(), None));
    }
    tracing::debug!(
        "Loading configuration values from [{env}.{}.{PARAMETERS_SECTION}] in config file at '{}'...",
        spec.config_key(),
        config.path().display()
    );
    let values = config.get_all(spec.config_path(), PARAMETERS_SECTION, &env);
    tracing::debug!("Configuration values are: {values:?}");
    Ok((values, Some(config.path().to_owned())))
}

#[cfg(unix)]
fn is_fifo(p: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata(p)
        .map(|m| m.file_type().is_fifo())
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_fifo(_: &Path) -> bool {
    false
}

/// `save_command_line_args_to_config`: with `--save-params`, write every option given on the
/// command line to `[<env>.<cmd>.parameters]` and the region to `[<env>.global.parameters]`.
pub fn save_params(inv: &Invocation, config_dir: &Path) -> Result<(), Error> {
    if !inv.flag("save_params") {
        return Ok(());
    }
    let file = inv.str("config_file").unwrap_or(DEFAULT_CONFIG_FILE_NAME);
    let path = config_dir.join(file);
    let dir = path.parent().unwrap_or(config_dir);
    let mut config = SamConfig::new(dir, path.file_name().and_then(|f| f.to_str()))?;
    let env = inv.config_env().to_owned();
    let mut saved = Map::new();
    // Keys are appended in click's processing order: command-line order.
    let given = inv.cli_order.iter().filter_map(|n| inv.param(n));
    for p in given {
        // `expose_value=False` options (`--region`, `--profile`, `--debug`,
        // `--beta-features`) never reach `ctx.params`, so upstream never saves them.
        let excluded = matches!(p.spec.name, "save_params" | "config_file" | "config_env")
            || p.spec.structured_output
            || !p.spec.expose_value;
        if excluded || p.source != Source::CommandLine || p.value.is_null() {
            continue;
        }
        config.put(
            inv.spec.path,
            PARAMETERS_SECTION,
            p.spec.name,
            p.value.clone(),
            &env,
        );
        saved.insert(p.spec.name.to_owned(), p.value.clone());
    }
    let region = inv
        .str("region")
        .map(str::to_owned)
        .unwrap_or_else(|| default_aws_region(inv.str("profile")));
    {
        config.put(
            &["global"],
            PARAMETERS_SECTION,
            "region",
            Value::String(region.clone()),
            &env,
        );
        saved.insert("region".into(), Value::String(region));
    }
    config.flush()?;
    tracing::info!(
        "Saved parameters to config file '{}' under environment '{env}': {saved:?}",
        file
    );
    Ok(())
}

/// `get_default_aws_region()`: botocore's `region` config variable, else `us-east-1`.
/// botocore reads `AWS_DEFAULT_REGION` (never `AWS_REGION`), then `region` in the profile's
/// section of the config file (`AWS_CONFIG_FILE`, default `~/.aws/config`); the profile is
/// `--profile`, else `AWS_DEFAULT_PROFILE` / `AWS_PROFILE`, else `default`.
pub fn default_aws_region(profile: Option<&str>) -> String {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    if let Some(r) = env("AWS_DEFAULT_REGION") {
        return r;
    }
    let profile = profile
        .map(str::to_owned)
        .or_else(|| env("AWS_DEFAULT_PROFILE"))
        .or_else(|| env("AWS_PROFILE"))
        .unwrap_or_else(|| "default".to_owned());
    let file = env("AWS_CONFIG_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(crate::spec::Dflt::home_path(".aws/config")));
    std::fs::read_to_string(file)
        .ok()
        .and_then(|text| config_file_region(&text, &profile))
        .unwrap_or_else(|| "us-east-1".to_owned())
}

/// botocore's `available_profiles` contains `profile`: a `[profile <name>]` (or `[default]`)
/// section of the config file (`AWS_CONFIG_FILE`, default `~/.aws/config`) or any section of
/// the shared credentials file (`AWS_SHARED_CREDENTIALS_FILE`, default `~/.aws/credentials`).
/// An explicit `--profile` outside this set raises botocore's `ProfileNotFound`.
pub fn profile_exists(profile: &str) -> bool {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let read = |var: &str, default: &str| {
        let file = env(var)
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(crate::spec::Dflt::home_path(default)));
        std::fs::read_to_string(file).unwrap_or_default()
    };
    let in_config = ini_sections(&read("AWS_CONFIG_FILE", ".aws/config"))
        .iter()
        .any(|n| match n.strip_prefix("profile ") {
            Some(p) => p.trim() == profile,
            None => n == "default" && profile == "default",
        });
    in_config
        || ini_sections(&read("AWS_SHARED_CREDENTIALS_FILE", ".aws/credentials"))
            .iter()
            .any(|n| n == profile)
}

/// Top-level `[section]` names of an ini file (indented lines are nested and skipped).
fn ini_sections(text: &str) -> Vec<String> {
    text.lines()
        .filter(|l| !l.starts_with([' ', '\t']))
        .filter_map(|l| {
            l.trim()
                .strip_prefix('[')
                .and_then(|l| l.strip_suffix(']'))
                .map(|n| n.trim().to_owned())
        })
        .collect()
}

/// `region` of `profile` in an AWS config file (botocore `raw_config_parse`: `[default]`
/// or `[profile name]`; indented lines are nested sub-sections and skipped).
pub(crate) fn config_file_region(text: &str, profile: &str) -> Option<String> {
    let mut in_section = false;
    for line in text.lines() {
        if line.starts_with([' ', '\t']) {
            continue;
        }
        let line = line.trim();
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            let name = name.trim();
            let name = name.strip_prefix("profile ").map_or(name, str::trim);
            in_section = name == profile;
            continue;
        }
        if in_section {
            if let Some((k, v)) = line.split_once('=') {
                if k.trim() == "region" && !v.trim().is_empty() {
                    return Some(v.trim().to_owned());
                }
            }
        }
    }
    None
}
