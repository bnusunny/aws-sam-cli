//! `sam traces` (`samcli/commands/traces/command.py`) over
//! `sam_deploy::observability::xray`.

use sam_deploy::observability as obs;

use super::logs::{clients, obs_error, output, parse_time, strings, Console};
use super::{CmdError, CmdResult};
use crate::params::Invocation;

pub async fn run(inv: &Invocation) -> CmdResult {
    let trace_ids = strings(inv.get("trace_id"));
    let start_ms = parse_time(inv.str("start_time"), "start-time")?;
    let end_ms = parse_time(inv.str("end_time"), "end-time")?.unwrap_or_else(obs::now_ms);
    if trace_ids.is_empty() && inv.flag("tail") {
        // shortcut: tailing (polling until Ctrl+C) is not ported.
        return Err(CmdError::Sam(sam_common::Error::NotImplemented(
            "sam traces --tail".into(),
        )));
    }
    let c = clients(inv).await;
    let mut console = Console::new();
    obs::xray::run_traces(&c, &trace_ids, start_ms, end_ms, output(inv), &mut console)
        .await
        .map_err(obs_error)
}
