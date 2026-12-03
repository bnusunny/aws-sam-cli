//! `sam logs` (`samcli/commands/logs/{command,validation_and_exception_handlers}.py`) over
//! `sam_deploy::observability`. Also the pieces `sam traces` shares (time options,
//! console sink, error mapping).

use std::io::IsTerminal;

use sam_deploy::observability::{self as obs, ObsError, Output, Sink};

use super::{common, CmdError, CmdResult};
use crate::params::Invocation;

/// The console: `click.echo` (ANSI stripped when stdout is not a terminal, as click does)
/// and `LOG.warning`.
pub(super) struct Console {
    tty: bool,
}

impl Console {
    pub(super) fn new() -> Self {
        Console {
            tty: std::io::stdout().is_terminal(),
        }
    }
}

impl Sink for Console {
    /// A closed reader (`sam logs --tail | head`) ends the process with exit 1, as click's
    /// `main` does on `BrokenPipeError`, instead of polling on.
    fn echo(&mut self, text: &str) {
        if self.tty {
            sam_common::console::stdout_write(text);
        } else {
            sam_common::console::stdout_write(&obs::pyfmt::strip_ansi(text));
        }
    }

    fn warn(&mut self, msg: &str) {
        tracing::warn!("{msg}");
    }
}

/// A `multiple=True` option's values.
pub(super) fn strings(v: &serde_json::Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s.as_str().map(str::to_owned))
        .collect()
}

/// `parse_time(value, name)` in milliseconds (UTC).
pub(super) fn parse_time(value: Option<&str>, name: &str) -> CmdResult<Option<i64>> {
    match value.filter(|v| !v.is_empty()) {
        None => Ok(None),
        Some(v) => obs::time::parse_date(v, obs::now_ms())
            .map(Some)
            .ok_or_else(|| super::user(format!("Unable to parse the time provided by '{name}'"))),
    }
}

/// `--output` (`text` unless `json`).
pub(super) fn output(inv: &Invocation) -> Output {
    match inv.str("output") {
        Some(o) if o.eq_ignore_ascii_case("json") => Output::Json,
        _ => Output::Text,
    }
}

pub(super) async fn clients(inv: &Invocation) -> CmdResult<obs::Clients> {
    let region = common::require_region(inv, common::NO_REGION)?;
    let cfg = sam_deploy::sdk::load_config(Some(region), common::profile(inv)).await;
    Ok(obs::Clients::from_config(&cfg))
}

/// `command_exception_handler`: `ClientError` -> `AWSServiceClientError` (with the
/// credentials hint), `BotoCoreError` -> `SDKError`, samcli errors as they are.
pub(super) fn obs_error(cmd: &str, e: ObsError) -> CmdError {
    if e.is_modeled() {
        return unexpected(cmd, &e);
    }
    match &e {
        ObsError::Service { .. } => super::user(format!(
            "{}\n\nFor more information please visit: https://docs.aws.amazon.com/cli/latest/userguide/cli-configure-files.html",
            e.botocore_text()
        )),
        _ => super::user(e.botocore_text()),
    }
}

/// A modelled botocore exception escapes samcli's handlers: click's top-level handler
/// prints it as an unexpected error (exit 1).
// shortcut: upstream also prints the Python traceback between the two parts.
fn unexpected(cmd: &str, e: &ObsError) -> CmdError {
    let code = e.code().unwrap_or_default();
    eprintln!(
        "\nError: {}\n\nAn unexpected error was encountered while executing \"sam {cmd}\".\nSearch for an existing issue:\nhttps://github.com/aws/aws-sam-cli/issues?q=is%3Aissue+is%3Aopen+Bug%3A%20sam%20{cmd}%20-%20{code}\nOr create a bug report:\nhttps://github.com/aws/aws-sam-cli/issues/new?template=Bug_report.md&title=Bug%3A%20sam%20{cmd}%20-%20{code}",
        e.botocore_text()
    );
    CmdError::Exit(1)
}

pub async fn run(inv: &Invocation) -> CmdResult {
    let names = strings(inv.get("name"));
    let stack_name = inv.str("stack_name").filter(|s| !s.is_empty());
    let cw_log_groups = strings(inv.get("cw_log_group"));
    // `stack_name_cw_log_group_validation`.
    if !names.is_empty() && stack_name.is_none() {
        return Err(CmdError::Usage(
            "Missing option. Please provide '--stack-name' when using '--name' option".into(),
        ));
    }
    if stack_name.is_none() && cw_log_groups.is_empty() {
        return Err(CmdError::Usage(
            "Missing option. Please provide '--stack-name' or '--cw-log-group'".into(),
        ));
    }
    if names.len() == 1 {
        sam_common::console::stdout_write(
            "You can now use 'sam logs' without --name parameter, which will pull the logs from all supported resources in your stack.\n",
        );
    }
    let start_ms = parse_time(inv.str("start_time"), "start-time")?;
    let end_ms = parse_time(inv.str("end_time"), "end-time")?.unwrap_or_else(obs::now_ms);
    let c = clients(inv).await?;
    let opts = obs::logs::LogsOptions {
        names,
        stack_name: stack_name.map(str::to_owned),
        filter: inv.str("filter").map(str::to_owned),
        include_traces: inv.flag("include_traces"),
        start_ms,
        end_ms,
        cw_log_groups,
        output: output(inv),
    };
    let mut console = Console::new();
    let result = if inv.flag("tail") {
        tail_logs(&c, &opts, &mut console).await
    } else {
        obs::logs::run(&c, &opts, &mut console).await
    };
    result.map_err(|e| match &e {
        // `_handle_client_error`.
        ObsError::Service {
            operation: "ListStackResources",
            code,
            ..
        } if code == "ValidationError" => super::user(format!(
            "Invalid --stack-name parameter. Stack with id '{}' does not exist",
            stack_name.unwrap_or_default()
        )),
        _ => obs_error("logs", e),
    })?;
    if inv.flag("tail") {
        let suggestions = format!(
            "\nCommands you can use next\n=========================\n[*] Tail Logs from All Support Resources and X-Ray: sam logs --stack-name {} --tail --include-traces\n[*] Tail X-Ray Information: sam traces --tail\n",
            stack_name.unwrap_or("None")
        );
        console.echo(&format!("{}\n", obs::pyfmt::fg(&suggestions, "yellow")));
    }
    Ok(())
}

async fn tail_logs(
    c: &obs::Clients,
    opts: &obs::logs::LogsOptions,
    console: &mut Console,
) -> Result<(), ObsError> {
    let mut pullers = obs::logs::pullers(c, opts, console).await?;
    tail_until_interrupted(c, &mut pullers, opts.start_ms, console).await
}

/// `ObservabilityCombinedPuller.tail`, ended by Ctrl+C (` CTRL+C received, cancelling...`).
pub(super) async fn tail_until_interrupted(
    c: &obs::Clients,
    pullers: &mut [obs::Puller],
    start_ms: Option<i64>,
    console: &mut Console,
) -> Result<(), ObsError> {
    tokio::select! {
        r = obs::tail(c, pullers, start_ms, console) => r,
        _ = tokio::signal::ctrl_c() => {
            tracing::info!(" CTRL+C received, cancelling...");
            Ok(())
        }
    }
}
