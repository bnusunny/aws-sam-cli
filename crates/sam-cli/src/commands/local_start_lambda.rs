//! `sam local start-lambda` (`samcli/commands/local/start_lambda/cli.py`,
//! `samcli/commands/local/lib/local_lambda_service.py`, `base_local_service.py`) over
//! `sam_local::lambda_service`.
//!
//! sam-rs deviation: the endpoint binds loopback only. A non-loopback `--host` is refused
//! before anything starts (upstream binds whatever it is given); so are a non-loopback
//! `--container-host-interface` and `--docker-network host` (sam-local).

use std::sync::Arc;

use sam_local::http_server;
use sam_local::lambda_service::LambdaService;
use sam_local::{LocalError, LocalLambdaRunner, WarmContainers};
use serde_json::Value;

use super::local_invoke::invoke_options;
use super::{user, CmdError, CmdResult};
use crate::params::Invocation;

const NEXT_COMMANDS: &str = "\nCommands you can use next\n=========================\n[*] Validate SAM template: sam validate\n[*] Test Function in the Cloud: sam sync --stack-name {{stack-name}} --watch\n[*] Deploy: sam deploy --guided\n";

pub async fn run(inv: &Invocation) -> CmdResult {
    tracing::debug!("local start_lambda command is called");
    refuse_unported(inv)?;
    let host = inv
        .str("host")
        .unwrap_or(sam_local::DEFAULT_HOST)
        .to_owned();
    // Loopback only (sam-rs deviation, see the module docs): refused before Docker or the
    // template are touched.
    http_server::check_host(&host).map_err(|e| user(e.to_string()))?;
    sam_local::docker::check_network(inv.str("docker_network")).map_err(|e| user(e.to_string()))?;
    let port = inv
        .get("port")
        .as_u64()
        .and_then(|p| u16::try_from(p).ok())
        .unwrap_or(sam_local::DEFAULT_LAMBDA_PORT);
    let functions: Vec<String> = inv
        .arguments
        .get("function_logical_ids")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    let warm = match inv.str("warm_containers").map(str::to_ascii_uppercase) {
        Some(m) if m == "EAGER" => Some(WarmContainers::Eager),
        Some(m) if m == "LAZY" => Some(WarmContainers::Lazy),
        _ => None,
    };
    if inv.flag("no_watch") && warm.is_none() {
        tracing::warn!("--no-watch was supplied without --warm-containers; the flag has no effect without warm containers and will be ignored.");
    }
    let mut opts = invoke_options(inv).await?;
    opts.warm_containers = warm;
    opts.debug_function = inv.str("debug_function").map(str::to_owned);

    // The signal handlers go in before EAGER warm-up creates containers: a Ctrl-C or
    // SIGTERM there stops the warm-up, and `commands::run` removes what it created.
    let runner = tokio::select! {
        r = LocalLambdaRunner::new(opts) => r.map_err(local_error)?,
        sig = sam_local::invoke::interrupted() => return interrupted_during_startup(sig),
    };
    // Review H2: refuse durable functions by name at start-up (exit 2), not at the first
    // request.
    sam_local::invoke::refuse_durable(runner.provider().get_all()).map_err(local_error)?;
    if !functions.is_empty() {
        check_function_ids(&runner, &functions)?;
    }
    let service = LambdaService::new(runner, functions);

    tracing::info!("Starting the Local Lambda Service. You can now invoke your Lambda Functions defined in your template through the endpoint.");
    tracing::debug!("Localhost server is starting up. Multi-threading = true");
    let listener = match http_server::bind(&host, port).await {
        Ok(l) => l,
        Err(LocalError::Io(e)) if e.kind() == std::io::ErrorKind::AddrInUse => {
            // werkzeug's run_simple on EADDRINUSE.
            eprintln!("Address already in use\nPort {port} is in use by another program. Either identify and stop that program, or start the server with a different port.");
            service.shutdown().await;
            return Err(CmdError::Exit(1));
        }
        Err(e) => {
            service.shutdown().await;
            return Err(local_error(e));
        }
    };
    http_server::log_stderr(&http_server::startup_banner(&host, port));

    let (tx, rx) = tokio::sync::oneshot::channel::<&'static str>();
    let svc = service.clone();
    let server = tokio::spawn(http_server::serve(
        listener,
        move |req| svc.clone().handle(req),
        async {
            let sig = sam_local::invoke::interrupted().await;
            let _ = tx.send(sig);
        },
    ));
    let served = server.await;
    let sig = rx.await.unwrap_or("SIGINT");
    if let Ok(Err(e)) = served {
        drain(&service).await;
        return Err(local_error(e));
    }
    if sig == "SIGTERM" {
        // ProcessSigTermException: no next-command hints, exit 0.
        tracing::debug!("Successfully exited SIGTERM terminated process");
    } else {
        // werkzeug swallows the KeyboardInterrupt; the command then prints its hints.
        println!("{NEXT_COMMANDS}");
    }
    drain(&service).await;
    Ok(())
}

/// Finish what is in flight and stop warm containers; a second signal stops waiting and
/// force-removes every container at once.
async fn drain(service: &Arc<LambdaService>) {
    tokio::select! {
        _ = service.shutdown() => {}
        _ = sam_local::invoke::interrupted() => {
            tracing::warn!("Interrupted again: not waiting for running invocations; removing their containers");
            sam_local::docker::cleanup_all().await;
        }
    }
}

/// A signal before the server started (EAGER warm-up): SIGINT is click's `Abort` (exit 1),
/// SIGTERM `ProcessSigTermException` (exit 0). The caller removes the containers.
pub(crate) fn interrupted_during_startup(sig: &str) -> CmdResult {
    tracing::debug!("{sig} received during start-up");
    if sig == "SIGTERM" {
        Ok(())
    } else {
        eprintln!("\nAborted!");
        Err(CmdError::Exit(1))
    }
}

/// `InvokeContext._validate_function_logical_ids`.
fn check_function_ids(runner: &LocalLambdaRunner, ids: &[String]) -> CmdResult {
    let all = runner.provider().get_all();
    let known = |id: &String| {
        all.iter()
            .any(|f| f.name == *id || f.function_id == *id || f.functionname == *id)
    };
    let mut invalid: Vec<&String> = ids.iter().filter(|i| !known(i)).collect();
    if invalid.is_empty() {
        return Ok(());
    }
    invalid.sort();
    invalid.dedup();
    let names = invalid
        .iter()
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let paths: Vec<String> = all.iter().map(|f| format!("'{}'", f.full_path())).collect();
    tracing::info!(
        "{names} not found. Possible options in your template: [{}]",
        paths.join(", ")
    );
    Err(user(format!(
        "Unable to find Function(s) with name(s) '{names}'"
    )))
}

/// Flags whose upstream behaviour sam-rs does not have yet: refused by name rather than
/// ignored.
fn refuse_unported(inv: &Invocation) -> CmdResult {
    let refuse = |flag: &str, why: &str| {
        Err(CmdError::Sam(sam_common::Error::NotImplemented(format!(
            "sam local start-lambda {flag} ({why})"
        ))))
    };
    if inv.str("hook_name").is_some() {
        return refuse("--hook-name", "Terraform hook support is not ported");
    }
    if inv.str("terraform_plan_file").is_some() {
        return refuse(
            "--terraform-plan-file",
            "Terraform hook support is not ported",
        );
    }
    if inv.flag("skip_prepare_infra") {
        return refuse(
            "--skip-prepare-infra",
            "Terraform hook support is not ported",
        );
    }
    // LANGUAGE-EXTENSIONS: upstream resolves `--language-extensions` /
    // SAM_CLI_ENABLE_LANGUAGE_EXTENSIONS (`resolve_language_extensions_enabled`) and expands
    // AWS::LanguageExtensions (Fn::ForEach, ...) in the template before the function
    // provider reads it. Call crates/cfn-language-extensions here once it lands.
    let env_on = std::env::var("SAM_CLI_ENABLE_LANGUAGE_EXTENSIONS")
        .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    if inv.get("language_extensions").as_bool().unwrap_or(env_on) {
        return refuse(
            "--language-extensions",
            "AWS::LanguageExtensions expansion is not ported",
        );
    }
    Ok(())
}

fn local_error(e: LocalError) -> CmdError {
    CmdError::Sam(e.into())
}
