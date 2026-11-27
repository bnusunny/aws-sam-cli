//! The durable side of invoking a `DurableConfig` function: `DurableLambdaContainer`
//! (`samcli/local/docker/durable_lambda_container.py`), the emulator's
//! `start_durable_execution` (`durable_functions_emulator_container.py`) and
//! `DurableCallbackHandler` (`samcli/lib/utils/durable_callback_handler.py`).
//!
//! The Lambda container itself is created and run by [`crate::invoke::LocalLambdaRunner`];
//! this module starts the execution on the emulator, which then invokes the container, and
//! polls the execution until it leaves `RUNNING`.

use std::collections::HashSet;
use std::io::{BufRead, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value};
use sha2::Digest;

use super::client::DurableFunctionsClient;
use super::format;
use crate::LocalError;

/// `X-Amz-Durable-Execution-Arn`: the header start-lambda and start-api answer with.
pub const EXECUTION_ARN_HEADER: &str = "X-Amz-Durable-Execution-Arn";

/// `sam-durable-function-<12 hex>`: the name (and hostname) a durable function's container
/// gets on the emulator's network (upstream uses `uuid4().hex[:12]`).
pub fn network_host() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seed = format!(
        "{}-{}-{nanos}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let hex: String = sha2::Sha256::digest(seed.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("sam-durable-function-{}", &hex[..12])
}

/// `start_durable_execution`: `POST /start-durable-execution` on the emulator's host port;
/// returns the response's `ExecutionArn` (`None` when it has none).
pub async fn start_durable_execution(
    emulator_port: u16,
    execution_name: Option<&str>,
    event: &str,
    lambda_endpoint: &str,
    durable_config: &Value,
) -> Result<Option<String>, LocalError> {
    let url = format!("http://localhost:{emulator_port}/start-durable-execution");
    let get = |k: &str| durable_config.get(k).cloned().unwrap_or(Value::Null);
    let mut payload = Map::new();
    payload.insert("AccountId".into(), "123456789012".into());
    payload.insert("FunctionName".into(), "function".into());
    payload.insert("FunctionQualifier".into(), "$LATEST".into());
    payload.insert(
        "ExecutionName".into(),
        execution_name.map_or(Value::Null, Value::from),
    );
    payload.insert("ExecutionTimeoutSeconds".into(), get("ExecutionTimeout"));
    payload.insert(
        "ExecutionRetentionPeriodDays".into(),
        get("RetentionPeriodInDays"),
    );
    payload.insert("Input".into(), event.into());
    payload.insert("LambdaEndpoint".into(), lambda_endpoint.into());
    let fail = |m: String| {
        let m = format!("Failed to start durable execution: {m}");
        tracing::error!("{m}");
        LocalError::User(m)
    };
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| fail(e.to_string()))?;
    let resp = http
        .post(&url)
        .header("Content-Type", "application/json")
        .body(Value::Object(payload).to_string())
        .send()
        .await
        .map_err(|e| fail(e.to_string()))?;
    let status = resp.status();
    let body = resp.text().await.map_err(|e| fail(e.to_string()))?;
    if status.is_client_error() || status.is_server_error() {
        // requests' `raise_for_status` text, plus upstream's status and body.
        let kind = if status.is_client_error() {
            "Client"
        } else {
            "Server"
        };
        return Err(fail(format!(
            "{} {kind} Error: {} for url: {url} - Status: {}, Response: {body}",
            status.as_u16(),
            status.canonical_reason().unwrap_or(""),
            status.as_u16()
        )));
    }
    let v: Value = serde_json::from_str(&body).map_err(|e| fail(e.to_string()))?;
    let arn = v
        .get("ExecutionArn")
        .and_then(Value::as_str)
        .map(str::to_owned);
    tracing::debug!(
        "Received execution ARN: {}",
        arn.as_deref().unwrap_or("None")
    );
    Ok(arn)
}

/// `format_next_commands_after_invoke`.
pub fn format_next_commands_after_invoke(execution_arn: &str) -> String {
    format!(
        "\nCommands you can use next\n=========================\n[*] Get execution details: sam local execution get {execution_arn}\n[*] View execution history: sam local execution history {execution_arn}\n"
    )
}

/// `_show_completion_commands`: the summary and the next commands, on stdout (CLI only).
pub fn show_completion_commands(execution_arn: &str, details: &Value) -> Result<(), LocalError> {
    let summary = format::format_execution_details(execution_arn, details, "summary")
        .map_err(LocalError::User)?;
    let mut out = std::io::stdout();
    let _ = writeln!(
        out,
        "{summary}\n{}",
        format_next_commands_after_invoke(execution_arn)
    );
    let _ = out.flush();
    Ok(())
}

/// `DurableCallbackHandler.check_for_pending_callbacks`: the first callback started and not
/// completed in the execution's history.
async fn pending_callback(client: &DurableFunctionsClient, arn: &str) -> Option<String> {
    tracing::debug!("Checking for pending callbacks in execution: {arn}");
    let history = match client.get_durable_execution_history(arn, false).await {
        Ok(h) => h,
        Err(e) => {
            tracing::error!("Failed to check callback history: {e}");
            return None;
        }
    };
    // Keyed by event `Id`, in first-seen order (a Python dict).
    let mut states: Vec<(Value, Option<String>, bool)> = Vec::new();
    for e in history["Events"].as_array().into_iter().flatten() {
        let id = e.get("Id").cloned().unwrap_or(Value::Null);
        match e.get("EventType").and_then(Value::as_str) {
            Some("CallbackStarted") => {
                let cb = e["CallbackStartedDetails"]["CallbackId"]
                    .as_str()
                    .map(str::to_owned);
                match states.iter_mut().find(|s| s.0 == id) {
                    Some(s) => *s = (id, cb, false),
                    None => states.push((id, cb, false)),
                }
            }
            Some("CallbackCompleted" | "CallbackFailed" | "CallbackSucceeded") => {
                if let Some(s) = states.iter_mut().find(|s| s.0 == id) {
                    s.2 = true;
                }
            }
            _ => {}
        }
    }
    states
        .into_iter()
        .find(|(_, cb, done)| !done && cb.as_deref().is_some_and(|c| !c.is_empty()))
        .and_then(|(_, cb, _)| cb)
}

/// One `click.prompt` line on the terminal: the answer, or `default` for an empty line.
fn prompt(text: &str, default: Option<&str>) -> Option<String> {
    let mut out = std::io::stdout();
    match default {
        Some(d) if !d.is_empty() => {
            let _ = write!(out, "{text} [{d}]: ");
        }
        _ => {
            let _ = write!(out, "{text}: ");
        }
    }
    let _ = out.flush();
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line).ok()? == 0 {
        return None;
    }
    let line = line.trim_end_matches(['\n', '\r']).to_owned();
    Some(if line.is_empty() {
        default.unwrap_or("").to_owned()
    } else {
        line
    })
}

/// `click.prompt("Enter choice", type=click.IntRange(1, 4), default=1)`.
fn prompt_choice() -> Option<u8> {
    loop {
        let v = prompt("Enter choice", Some("1"))?;
        match v.trim().parse::<i64>() {
            Ok(n @ 1..=4) => return Some(n as u8),
            Ok(n) => println!("Error: {n} is not in the range 1<=x<=4."),
            Err(_) => println!("Error: '{v}' is not a valid integer."),
        }
    }
}

/// What the terminal user chose for a pending callback.
enum Answer {
    Success(String),
    Failure(String, Option<String>),
    Heartbeat,
    Stop(String, Option<String>),
}

/// The menu of `prompt_callback_response` (blocking; terminal only).
fn ask_callback_response() -> Option<Answer> {
    println!("Choose an action:");
    println!("  1. Send callback success");
    println!("  2. Send callback failure");
    println!("  3. Send callback heartbeat");
    println!("  4. Stop execution");
    let optional = |t: &str| prompt(t, None).filter(|s| !s.is_empty());
    Some(match prompt_choice()? {
        1 => Answer::Success(prompt("Enter success result (optional)", None)?),
        2 => Answer::Failure(
            prompt("Enter error message", Some("User cancelled"))?,
            optional("Enter error type (optional)"),
        ),
        3 => Answer::Heartbeat,
        _ => Answer::Stop(
            prompt("Enter error message", Some("Execution stopped by user"))?,
            optional("Enter error type (optional)"),
        ),
    })
}

/// `prompt_callback_response`: `true` when a callback (or the stop) was sent.
async fn prompt_callback_response(
    client: &DurableFunctionsClient,
    arn: &str,
    callback_id: &str,
    prompted: &Mutex<HashSet<String>>,
    done: &AtomicBool,
) -> bool {
    {
        let mut p = prompted.lock().unwrap_or_else(|e| e.into_inner());
        if p.contains(callback_id) || done.load(Ordering::SeqCst) {
            return false;
        }
        p.insert(callback_id.to_owned());
    }
    println!("\n🔄 Execution is waiting for callback: {callback_id}");
    // Only prompt when there is a terminal to answer it.
    if !std::io::stdin().is_terminal() {
        return false;
    }
    let Ok(Some(answer)) = tokio::task::spawn_blocking(ask_callback_response).await else {
        return false;
    };
    if done.load(Ordering::SeqCst) {
        println!("⚠️  Execution already completed, callback no longer needed");
        return false;
    }
    let sent = match &answer {
        Answer::Success(result) => client
            .send_callback_success(callback_id, Some(result))
            .await
            .map(|_| ("✅ Callback success sent", true)),
        Answer::Failure(msg, ty) => client
            .send_callback_failure(callback_id, None, &[], ty.as_deref(), Some(msg))
            .await
            .map(|_| ("❌ Callback failure sent", true)),
        Answer::Heartbeat => client
            .send_callback_heartbeat(callback_id)
            .await
            .map(|_| ("💓 Callback heartbeat sent", false)),
        Answer::Stop(msg, ty) => client
            .stop_durable_execution(arn, Some(msg), ty.as_deref(), None, &[])
            .await
            .map(|_| ("🛑 Execution stopped", true)),
    };
    match sent {
        Ok((text, sent)) => {
            println!("{text}");
            sent
        }
        Err(e) => {
            tracing::error!("Failed to send callback: {e}");
            println!("❌ Failed to send callback: {e}");
            false
        }
    }
}

/// `_wait_for_execution`: poll every second until the execution leaves `RUNNING`; the final
/// details, or after a failed poll the last good ones (`None` when the first poll failed). In
/// the CLI (`cli`), a pending callback is announced (and on a terminal, answered through the
/// menu) on a task of its own.
pub async fn wait_for_execution(
    client: &DurableFunctionsClient,
    arn: &str,
    cli: bool,
) -> Option<Value> {
    let done = Arc::new(AtomicBool::new(false));
    let prompted = Arc::new(Mutex::new(HashSet::new()));
    let mut callback_task: Option<tokio::task::JoinHandle<()>> = None;
    let finish = |task: Option<tokio::task::JoinHandle<()>>| async move {
        if let Some(t) = task {
            let _ = tokio::time::timeout(Duration::from_millis(500), t).await;
        }
    };
    // Upstream's `execution_details`: a failed poll returns the last good one (or `None`).
    let mut last: Option<Value> = None;
    loop {
        tracing::debug!("Polling execution status for ARN: {arn}");
        let details = match client.get_durable_execution(arn).await {
            Ok(d) => last.insert(d),
            Err(e) => {
                tracing::error!("Error polling execution status: {e}");
                done.store(true, Ordering::SeqCst);
                finish(callback_task).await;
                return last;
            }
        };
        if details.get("Status").and_then(Value::as_str) != Some("RUNNING") {
            done.store(true, Ordering::SeqCst);
            finish(callback_task).await;
            return last;
        }
        if cli && callback_task.as_ref().is_none_or(|t| t.is_finished()) {
            if let Some(id) = pending_callback(client, arn).await {
                let (client, arn) = (client.clone(), arn.to_owned());
                let (done, prompted) = (done.clone(), prompted.clone());
                callback_task = Some(tokio::spawn(async move {
                    if done.load(Ordering::SeqCst) {
                        return;
                    }
                    // Let the function logs settle after the invocation is suspended.
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    if prompt_callback_response(&client, &arn, &id, &prompted, &done).await {
                        println!("\n{}", "─".repeat(80));
                    }
                }));
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_hosts_are_unique_and_shaped_like_upstream() {
        let (a, b) = (network_host(), network_host());
        assert_ne!(a, b);
        let hex = a.strip_prefix("sam-durable-function-").unwrap();
        assert_eq!(hex.len(), 12);
        assert!(hex.bytes().all(|c| c.is_ascii_hexdigit()));
    }

    /// Review r10/w2 F5: a poll that fails after a good one returns the good one, as
    /// upstream's `except Exception: break` → `return execution_details` does.
    #[tokio::test]
    async fn failed_poll_returns_last_details() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for (i, s) in l.incoming().enumerate() {
                let Ok(mut s) = s else { break };
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let (status, extra, body) = if i == 0 {
                    (
                        "200 OK",
                        "",
                        r#"{"Status":"RUNNING","DurableExecutionArn":"a"}"#,
                    )
                } else {
                    (
                        "404 Not Found",
                        "x-amzn-errortype: ResourceNotFoundException\r\n",
                        r#"{"message":"gone"}"#,
                    )
                };
                let _ = write!(
                    s,
                    "HTTP/1.1 {status}\r\n{extra}content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let client = DurableFunctionsClient::create("127.0.0.1", port).unwrap();
        let d = wait_for_execution(&client, "a", false)
            .await
            .expect("last details");
        assert_eq!(d["Status"], "RUNNING");
    }

    #[test]
    fn next_commands_match_upstream() {
        assert_eq!(
            format_next_commands_after_invoke("a/b"),
            "\nCommands you can use next\n=========================\n[*] Get execution details: sam local execution get a/b\n[*] View execution history: sam local execution history a/b\n"
        );
    }
}
