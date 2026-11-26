//! The m2 fake's `xray` service (restJson).
//!
//! State (case.json `seed.xray`):
//! `{"traces": [<Trace>, ...], "revisions": {"<trace id>": n}, "partial": ["<trace id>"],
//!   "services": [<Service>, ...]}`. A `Trace` is written in model order (`Id`, `Duration`,
//! `LimitExceeded`, `Segments: [{"Id", "Document": "<json string>"}]`).
//!
//! - `POST /TraceSummaries`: one summary per trace whose id time (`1-<hex secs>-...`) is in
//!   `[StartTime, EndTime]` (`Revision` from `revisions`, default 1; `IsPartial` for ids in
//!   `partial`); a window over 24 hours is `InvalidRequestException`, as X-Ray limits it.
//!   `page_size` pages the summaries (`NextToken`).
//!   With `"any_window": true` every trace is summarized whatever the window (`--tail`
//!   cases: the tail window runs to the real clock, the seeded traces are fixed).
//! - `POST /Traces`: the requested traces in request order; unknown ids are
//!   `UnprocessedTraceIds`.
//! - `POST /ServiceGraph`: the request's window and the seeded `services`.

use super::*;

fn trace_secs(id: &str) -> Option<f64> {
    let hex = id.split('-').nth(1)?;
    i64::from_str_radix(hex, 16).ok().map(|s| s as f64)
}

pub(super) fn handle(req: &Request, state: &mut Value) -> Response {
    let body = body_json(req);
    let traces: Vec<Value> = state["traces"].as_array().cloned().unwrap_or_default();
    match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/TraceSummaries") => {
            let start = body["StartTime"].as_f64().unwrap_or(f64::MIN);
            let end = body["EndTime"].as_f64().unwrap_or(f64::MAX);
            let any_window = state["any_window"].as_bool().unwrap_or(false);
            if !any_window && end - start > 86_400.0 {
                return rest_json_err(
                    400,
                    "InvalidRequestException",
                    "Time range cannot be longer than 24 hours",
                );
            }
            let partial: Vec<&str> = state["partial"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let summaries: Vec<Value> = traces
                .iter()
                .filter(|t| {
                    trace_secs(t["Id"].as_str().unwrap_or(""))
                        .is_some_and(|s| any_window || (s >= start.floor() && s <= end))
                })
                .map(|t| {
                    let id = t["Id"].as_str().unwrap_or("");
                    json!({
                        "Id": id,
                        "Duration": t["Duration"],
                        "HasFault": false,
                        "HasError": false,
                        "HasThrottle": false,
                        "IsPartial": partial.contains(&id),
                        "Revision": state["revisions"][id].as_i64().unwrap_or(1),
                    })
                })
                .collect();
            // `seed.xray.page_size`: pages of that many summaries, `NextToken` = next index.
            let size = state["page_size"]
                .as_u64()
                .map_or(summaries.len().max(1), |n| n as usize);
            let from = body["NextToken"]
                .as_str()
                .and_then(|t| t.parse::<usize>().ok())
                .unwrap_or(0)
                .min(summaries.len());
            let to = (from + size).min(summaries.len());
            let mut resp = json!({"TraceSummaries": summaries[from..to], "ApproximateTime": body["EndTime"], "TracesProcessedCount": to - from});
            if to < summaries.len() {
                resp["NextToken"] = json!(to.to_string());
            }
            json_ok(200, &resp)
        }
        ("POST", "/Traces") => {
            let mut found = Vec::new();
            let mut missing = Vec::new();
            for id in body["TraceIds"].as_array().into_iter().flatten() {
                match traces.iter().find(|t| t["Id"] == *id) {
                    Some(t) => found.push(t.clone()),
                    None => missing.push(id.clone()),
                }
            }
            json_ok(
                200,
                &json!({"Traces": found, "UnprocessedTraceIds": missing}),
            )
        }
        ("POST", "/ServiceGraph") => json_ok(
            200,
            &json!({
                "StartTime": body["StartTime"],
                "EndTime": body["EndTime"],
                "Services": state["services"].as_array().cloned().unwrap_or_default(),
                "ContainsOldGroupVersions": false,
            }),
        ),
        _ => rest_json_err(
            400,
            "UnknownOperationException",
            &format!(
                "m2 fake: unsupported xray request {} {}",
                req.method, req.path
            ),
        ),
    }
}
