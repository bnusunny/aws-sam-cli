//! `sam local execution {get,history,stop}` (`samcli/commands/local/execution/*/cli.py`) over
//! `sam_local::durable`: call the durable emulator and print upstream's summary, table or
//! JSON. Any failure is `UserException(str(ex))`.

use sam_local::durable::{format, with_durable_context};
use sam_local::LocalError;

use super::local_callback::{argument, client_error, echo, local_error, strings};
use super::{user, CmdResult};
use crate::params::Invocation;

pub async fn get(inv: &Invocation) -> CmdResult {
    let arn = argument(inv, "durable_execution_arn").to_owned();
    let fmt = inv.str("format").unwrap_or("summary").to_owned();
    tracing::debug!("Getting durable execution details for ARN '{arn}'");
    let a = arn.clone();
    let details = with_durable_context(|c| async move {
        tracing::debug!("Calling get_durable_execution for ARN: {a}");
        c.get_durable_execution(&a).await.map_err(client_error)
    })
    .await
    .map_err(local_error)?;
    tracing::debug!("Durable execution details retrieved successfully");
    let text = format::format_execution_details(&arn, &details, &fmt).map_err(user)?;
    echo(&text)
}

pub async fn history(inv: &Invocation) -> CmdResult {
    let arn = argument(inv, "durable_execution_arn").to_owned();
    let fmt = inv.str("format").unwrap_or("table").to_owned();
    tracing::debug!("Getting durable execution history for ARN '{arn}'");
    let a = arn.clone();
    let history = with_durable_context(|c| async move {
        tracing::debug!("Calling get_durable_execution_history for ARN: {a}");
        c.get_durable_execution_history(&a, true)
            .await
            .map_err(client_error)
    })
    .await
    .map_err(local_error)?;
    tracing::debug!("Durable execution history retrieved successfully");
    echo(&format::format_execution_history(&history, &fmt, &arn))
}

pub async fn stop(inv: &Invocation) -> CmdResult {
    let arn = argument(inv, "durable_execution_arn").to_owned();
    let error_message = inv.str("error_message").map(str::to_owned);
    let error_type = inv.str("error_type").map(str::to_owned);
    let error_data = inv.str("error_data").map(str::to_owned);
    let stack_trace = strings(inv, "stack_trace");
    tracing::debug!("Stopping durable execution for ARN '{arn}'");
    let (a, m, t, d) = (
        arn.clone(),
        error_message.clone(),
        error_type.clone(),
        error_data.clone(),
    );
    with_durable_context(|c| async move {
        c.stop_durable_execution(&a, m.as_deref(), t.as_deref(), d.as_deref(), &stack_trace)
            .await
            .map_err(client_error)
    })
    .await
    .map_err(|e: LocalError| local_error(e))?;
    tracing::debug!("Durable execution stopped successfully");
    echo(&format::format_stop_execution_message(
        &arn,
        error_type.as_deref(),
        error_message.as_deref(),
        error_data.as_deref(),
    ))
}
