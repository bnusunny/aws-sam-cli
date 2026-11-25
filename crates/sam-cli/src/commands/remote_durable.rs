//! `sam remote callback fail|heartbeat|succeed` and `sam remote execution get|history|stop`
//! (r7, upstream `samcli/commands/remote/{callback,execution}`), over
//! `sam_deploy::remote::durable`.

use serde_json::Value;

use sam_deploy::remote::durable::{format, DurableClient, DurableError, ErrorFields};

use super::{common, user, CmdError, CmdResult};
use crate::params::Invocation;

/// `samcli.cli.types.DurableExecutionArnType.pattern`.
const DURABLE_EXECUTION_ARN: &str = r"^arn:([a-zA-Z0-9-]+):lambda:([a-zA-Z0-9-]+):(\d{12}):function:([a-zA-Z0-9_-]+):(\$LATEST(?:\.PUBLISHED)?|[0-9]+)/durable-execution/([a-zA-Z0-9_-]+)/([a-zA-Z0-9_-]+)$";

pub async fn run(inv: &Invocation) -> CmdResult {
    match inv.spec.path {
        ["remote", "callback", leaf] => {
            let callback_id = argument(inv, "callback_id");
            let client = client(inv).await;
            callback(inv, &client, leaf, &callback_id).await
        }
        ["remote", "execution", leaf] => {
            let arn = execution_arn(inv)?;
            let client = client(inv).await;
            execution(inv, &client, leaf, &arn).await
        }
        _ => Err(CmdError::Sam(sam_common::Error::NotImplemented(format!(
            "sam {}",
            inv.spec.path.join(" ")
        )))),
    }
}

fn argument(inv: &Invocation, name: &str) -> String {
    inv.arguments
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// The `DURABLE_EXECUTION_ARN` argument, checked as `DurableExecutionArnType` (click
/// `BadParameter`, exit 2).
fn execution_arn(inv: &Invocation) -> CmdResult<String> {
    let arn = argument(inv, "durable_execution_arn");
    let re = regex::Regex::new(DURABLE_EXECUTION_ARN).expect("static regex");
    if !re.is_match(&arn) {
        // click's frame, with the usage line wrapped as samcli's formatter wraps it (the
        // shared `cli::click_usage_error` does not wrap; see `wrapped_usage`).
        let cmd = std::iter::once("sam")
            .chain(inv.spec.path.iter().copied())
            .collect::<Vec<_>>()
            .join(" ");
        eprint!(
            "\n{}\nTry '{cmd} -h' for help.\n\nError: Invalid value for 'DURABLE_EXECUTION_ARN': Invalid Durable Execution ARN format: {arn}\n",
            wrapped_usage(&cmd, "[OPTIONS] DURABLE_EXECUTION_ARN")
        );
        return Err(CmdError::Exit(2));
    }
    Ok(arn)
}

/// samcli's `CommandHelpTextFormatter.write_usage` without a terminal: click's
/// `HelpFormatter.write_usage` at width 75 (`max(80 - 5, 60)`), with `Usage:` and the
/// program name styled, so the first line's `TextWrapper` counts 20 invisible ANSI bytes
/// (stripped on output) against its width.
fn wrapped_usage(prog: &str, args: &str) -> String {
    const WIDTH: usize = 75;
    const ANSI: usize = 20;
    let prefix = format!("Usage: {prog} ");
    let indent = prefix.chars().count();
    // textwrap chunks, reversed (words and the single spaces between them).
    let mut chunks: Vec<String> = Vec::new();
    for (i, w) in args.split(' ').enumerate() {
        if i > 0 {
            chunks.push(" ".into());
        }
        chunks.push(w.into());
    }
    chunks.reverse();
    let mut lines: Vec<String> = Vec::new();
    while !chunks.is_empty() {
        let width = WIDTH - indent - if lines.is_empty() { ANSI } else { 0 };
        if !lines.is_empty() && chunks.last().is_some_and(|c| c.trim().is_empty()) {
            chunks.pop();
        }
        let mut cur: Vec<String> = Vec::new();
        let mut cur_len = 0;
        while let Some(c) = chunks.last() {
            let l = c.chars().count();
            if cur_len + l <= width {
                cur_len += l;
                cur.push(chunks.pop().unwrap_or_default());
            } else {
                break;
            }
        }
        if let Some(c) = chunks.last_mut() {
            if c.chars().count() > width {
                let space_left = width.saturating_sub(cur_len).max(1);
                let head: String = c.chars().take(space_left).collect();
                let tail: String = c.chars().skip(space_left).collect();
                cur.push(head);
                *c = tail;
            }
        }
        if cur.last().is_some_and(|c| c.trim().is_empty()) {
            cur.pop();
        }
        if !cur.is_empty() {
            let lead = if lines.is_empty() {
                prefix.clone()
            } else {
                " ".repeat(indent)
            };
            lines.push(format!("{lead}{}", cur.concat()));
        }
    }
    lines.join("\n")
}

/// `Session(profile_name, region_name).client("lambda")`.
async fn client(inv: &Invocation) -> DurableClient {
    let cfg = sam_deploy::sdk::load_config(common::region(inv), common::profile(inv)).await;
    DurableClient::from_config(&cfg)
}

fn error_fields(inv: &Invocation) -> ErrorFields {
    ErrorFields {
        error_message: inv.str("error_message").map(str::to_owned),
        error_type: inv.str("error_type").map(str::to_owned),
        error_data: inv.str("error_data").map(str::to_owned),
        stack_trace: inv
            .get("stack_trace")
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
    }
}

/// `UserException(str(ex))`.
fn failed(e: DurableError) -> CmdError {
    user(e.message())
}

/// `DurableExecutionNotFound` for a `ResourceNotFoundException` (get / history).
fn not_found_or(e: DurableError, arn: &str) -> CmdError {
    if e.code() == Some("ResourceNotFoundException") {
        user(format!("Durable execution not found: {arn}"))
    } else {
        failed(e)
    }
}

async fn callback(
    inv: &Invocation,
    client: &DurableClient,
    leaf: &str,
    callback_id: &str,
) -> CmdResult {
    let msg = match leaf {
        "succeed" => {
            let result = inv.str("result");
            client
                .send_callback_success(callback_id, result)
                .await
                .map_err(failed)?;
            format::format_callback_success_message(callback_id, result)
        }
        "fail" => {
            let e = error_fields(inv);
            client
                .send_callback_failure(callback_id, &e)
                .await
                .map_err(failed)?;
            format::format_callback_failure_message(
                callback_id,
                e.error_data.as_deref(),
                e.error_type.as_deref(),
                e.error_message.as_deref(),
            )
        }
        _ => {
            client
                .send_callback_heartbeat(callback_id)
                .await
                .map_err(failed)?;
            format::format_callback_heartbeat_message(callback_id)
        }
    };
    println!("{msg}");
    Ok(())
}

async fn execution(inv: &Invocation, client: &DurableClient, leaf: &str, arn: &str) -> CmdResult {
    let msg = match leaf {
        "get" => {
            let fmt = inv.str("format").unwrap_or("summary");
            let details = client
                .get_durable_execution(arn)
                .await
                .map_err(|e| not_found_or(e, arn))?;
            format::format_execution_details(arn, &details, fmt)
        }
        "history" => {
            let fmt = inv.str("format").unwrap_or("table");
            let history = client
                .get_durable_execution_history(arn)
                .await
                .map_err(|e| not_found_or(e, arn))?;
            format::format_execution_history(&history, fmt, arn)
        }
        _ => {
            let e = error_fields(inv);
            client
                .stop_durable_execution(arn, &e)
                .await
                .map_err(failed)?;
            format::format_stop_execution_message(
                arn,
                e.error_type.as_deref(),
                e.error_message.as_deref(),
                e.error_data.as_deref(),
            )
        }
    };
    println!("{msg}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::wrapped_usage;

    #[test]
    fn usage_wraps_like_samcli() {
        assert_eq!(
            wrapped_usage("sam remote execution history", "[OPTIONS] DURABLE_EXECUTION_ARN"),
            "Usage: sam remote execution history [OPTIONS] DURABLE_E\n                                    XECUTION_ARN"
        );
        assert_eq!(
            wrapped_usage("sam remote execution stop", "[OPTIONS] DURABLE_EXECUTION_ARN"),
            "Usage: sam remote execution stop [OPTIONS]\n                                 DURABLE_EXECUTION_ARN"
        );
        assert_eq!(
            wrapped_usage("sam local invoke", "[OPTIONS] [FUNCTION_LOGICAL_ID]"),
            "Usage: sam local invoke [OPTIONS] [FUNCTION_LOGICAL_ID]"
        );
    }
}
