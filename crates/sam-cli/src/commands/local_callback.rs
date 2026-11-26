//! `sam local callback {succeed,fail,heartbeat}` (`samcli/commands/local/callback/*/cli.py`)
//! over `sam_local::durable`: send the callback through the durable emulator (started, attached
//! to, or external) and print upstream's message. Any failure is `UserException(str(ex))`.

use std::io::Write;

use sam_local::durable::{format, with_durable_context, DurableError};
use sam_local::LocalError;
use serde_json::Value;

use super::{user, CmdError, CmdResult};
use crate::params::Invocation;

pub(crate) fn argument<'a>(inv: &'a Invocation, name: &str) -> &'a str {
    inv.arguments
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or("")
}

pub(crate) fn strings(inv: &Invocation, name: &str) -> Vec<String> {
    inv.get(name)
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect()
}

pub(crate) fn local_error(e: LocalError) -> CmdError {
    user(e.to_string())
}

pub(crate) fn client_error(e: DurableError) -> LocalError {
    e.into()
}

/// `click.echo(text)`.
pub(crate) fn echo(text: &str) -> CmdResult {
    let mut out = std::io::stdout();
    writeln!(out, "{text}")?;
    out.flush()?;
    Ok(())
}

pub async fn succeed(inv: &Invocation) -> CmdResult {
    let id = argument(inv, "callback_id").to_owned();
    let result = inv.str("result").map(str::to_owned);
    tracing::debug!("Sending success callback for ID '{id}'");
    let (i, r) = (id.clone(), result.clone());
    with_durable_context(|c| async move {
        c.send_callback_success(&i, r.as_deref().filter(|s| !s.is_empty()))
            .await
            .map_err(client_error)
    })
    .await
    .map_err(local_error)?;
    tracing::debug!("Success callback sent successfully");
    echo(&format::format_callback_success_message(
        &id,
        result.as_deref(),
    ))
}

pub async fn fail(inv: &Invocation) -> CmdResult {
    let id = argument(inv, "callback_id").to_owned();
    let error_data = inv.str("error_data").map(str::to_owned);
    let error_type = inv.str("error_type").map(str::to_owned);
    let error_message = inv.str("error_message").map(str::to_owned);
    let stack_trace = strings(inv, "stack_trace");
    tracing::debug!("Sending failure callback for ID '{id}'");
    let (i, d, t, m) = (
        id.clone(),
        error_data.clone(),
        error_type.clone(),
        error_message.clone(),
    );
    with_durable_context(|c| async move {
        c.send_callback_failure(&i, d.as_deref(), &stack_trace, t.as_deref(), m.as_deref())
            .await
            .map_err(client_error)
    })
    .await
    .map_err(local_error)?;
    tracing::debug!("Failure callback sent successfully");
    echo(&format::format_callback_failure_message(
        &id,
        error_data.as_deref(),
        error_type.as_deref(),
        error_message.as_deref(),
    ))
}

pub async fn heartbeat(inv: &Invocation) -> CmdResult {
    let id = argument(inv, "callback_id").to_owned();
    tracing::debug!("Sending heartbeat callback for ID '{id}'");
    let i = id.clone();
    with_durable_context(
        |c| async move { c.send_callback_heartbeat(&i).await.map_err(client_error) },
    )
    .await
    .map_err(local_error)?;
    tracing::debug!("Heartbeat callback sent successfully");
    echo(&format::format_callback_heartbeat_message(&id))
}
