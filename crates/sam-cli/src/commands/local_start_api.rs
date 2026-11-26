//! `sam local start-api` (`samcli/commands/local/start_api/cli.py`,
//! `samcli/commands/local/lib/local_api_service.py`, `samcli/local/services/base_local_service.py`)
//! over `sam_local::apigw`.
//!
//! sam-rs deviations: the listener only binds loopback (`--host` must be a loopback address);
//! `--hook-name`/`--terraform-plan-file` are refused as not implemented; invokes are
//! serialized (upstream's threaded werkzeug server can run several cold containers at once).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sam_local::apigw::{self, ApiService};
use sam_local::invoke::{LocalLambdaRunner, WarmContainers};
use sam_local::providers::{self, StackOptions};
use sam_local::LocalError;
use serde_json::{Map, Value};

use super::local_invoke::invoke_options;
use super::{user, CmdError, CmdResult};
use crate::params::Invocation;

/// `generate_next_command_recommendation` for start-api, as `click.secho` prints it.
const NEXT_COMMANDS: &str = "\nCommands you can use next\n=========================\n[*] Validate SAM template: sam validate\n[*] Test Function in the Cloud: sam sync --stack-name {{stack-name}} --watch\n[*] Deploy: sam deploy --guided\n\n";

const BROWSE: &str = "You can now browse to the above endpoints to invoke your functions. You do not need to restart/reload SAM CLI while working on your functions, changes will be reflected instantly/automatically. If you used sam build before running local commands, you will need to re-run sam build for the changes to be picked up. You only need to restart SAM CLI if you update your AWS SAM template";

fn local_error(e: LocalError) -> CmdError {
    CmdError::Sam(e.into())
}

/// `%Y-%m-%d %H:%M:%S` (UTC) for the lines upstream logs through werkzeug's logger.
fn log_time() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let (y, mo, d, h, mi, s) = apigw::event::civil(secs);
    format!("{y}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}")
}

pub async fn run(inv: &Invocation) -> CmdResult {
    // `click.Path(exists=True)` on both options: a parse-time usage error (exit 2).
    // shortcut: checked in declaration order (cert, then key), not click's command-line order.
    for name in ["ssl_cert_file", "ssl_key_file"] {
        if let Some(p) = inv.str(name).filter(|p| !Path::new(p).exists()) {
            return Err(super::common::bad_parameter(
                inv,
                name,
                &format!("Path '{p}' does not exist."),
            ));
        }
    }
    let host = inv
        .str("host")
        .unwrap_or(sam_local::DEFAULT_HOST)
        .to_owned();
    let port = inv
        .get("port")
        .as_u64()
        .and_then(|p| u16::try_from(p).ok())
        .unwrap_or(sam_local::DEFAULT_API_PORT);
    // sam-rs deviation (safety): refuse non-loopback hosts before anything starts.
    sam_local::http_server::check_host(&host).map_err(local_error)?;
    if inv.str("hook_name").is_some() || inv.str("terraform_plan_file").is_some() {
        // shortcut: the hook packages (terraform) are not ported.
        return Err(user(
            "--hook-name / --terraform-plan-file are not implemented in sam-rs yet",
        ));
    }
    // Not ported yet (Terraform hook): refused by name rather than ignored.
    if inv.flag("skip_prepare_infra") {
        return Err(user(
            "--skip-prepare-infra is not implemented in sam-rs yet",
        ));
    }
    // sam-rs deviation (safety), refused up front rather than on every request.
    sam_local::docker::check_network(inv.str("docker_network")).map_err(|e| user(e.to_string()))?;
    let warm = match inv.str("warm_containers") {
        Some("EAGER") => Some(WarmContainers::Eager),
        Some("LAZY") => Some(WarmContainers::Lazy),
        _ => None,
    };
    if inv.flag("no_watch") && warm.is_none() {
        tracing::warn!("--no-watch was supplied without --warm-containers; the flag has no effect without warm containers and will be ignored.");
    }
    let opts = sam_local::LocalInvokeOptions {
        warm_containers: warm,
        no_watch: inv.flag("no_watch"),
        debug_function: inv.str("debug_function").map(str::to_owned),
        ..invoke_options(inv).await?
    };
    // shortcut: no STS client yet, so upstream's fallback account id path every time (as
    // `local invoke`).

    let template = if opts.template_file.is_relative() {
        std::env::current_dir()?.join(&opts.template_file)
    } else {
        opts.template_file.clone()
    };
    let mut global = Map::new();
    if let Some(r) = &opts.region {
        global.insert("AWS::Region".into(), Value::String(r.clone()));
    }
    let (stacks, _) = providers::get_stacks_with_language_extensions(
        &template,
        &StackOptions {
            parameter_overrides: opts.parameter_overrides.clone(),
            global_parameter_overrides: global,
        },
        opts.language_extensions,
    )
    .map_err(local_error)?;
    // `InvokeContext.get_cwd`.
    let cwd: PathBuf = match &opts.docker_volume_basedir {
        Some(b) => b.clone(),
        None => template.parent().map(Path::to_path_buf).unwrap_or_default(),
    };
    // Signal handlers before EAGER warm-up (see start-lambda).
    let runner = tokio::select! {
        r = LocalLambdaRunner::new(opts) => r.map_err(local_error)?,
        sig = sam_local::invoke::interrupted() => {
            return super::local_start_lambda::interrupted_during_startup(sig)
        }
    };
    // Review H2: refuse durable functions by name at start-up (exit 2), not at the first
    // request.
    sam_local::invoke::refuse_durable(runner.provider().get_all()).map_err(local_error)?;
    let runner = Arc::new(tokio::sync::Mutex::new(runner));
    let result = serve(inv, &host, port, &stacks, &cwd, runner.clone()).await;
    // Idle: stop the warm containers. An invoke still running (the signal came mid-request):
    // do not wait for it; remove every container now, including one being created.
    match runner.try_lock() {
        Ok(mut r) => r.shutdown().await,
        Err(_) => sam_local::docker::shutdown_all().await,
    }
    match result? {
        Stop::Interrupt => {
            print!("{NEXT_COMMANDS}");
            Ok(())
        }
        Stop::Terminate => Ok(()),
    }
}

enum Stop {
    Interrupt,
    Terminate,
}

async fn serve(
    inv: &Invocation,
    host: &str,
    port: u16,
    stacks: &[providers::Stack],
    cwd: &Path,
    runner: Arc<tokio::sync::Mutex<LocalLambdaRunner>>,
) -> CmdResult<Stop> {
    let api =
        apigw::collect_api(stacks, cwd, inv.flag("disable_authorizer")).map_err(local_error)?;
    if api.routes.is_empty() {
        return Err(user(
            "Template does not have any APIs connected to Lambda functions",
        ));
    }
    let static_dir = inv
        .str("static_dir")
        .filter(|s| !s.is_empty())
        .map(|s| cwd.join(s))
        .filter(|p| p.exists());
    if let Some(p) = &static_dir {
        tracing::info!("Mounting static files from {} at /", p.display());
    }
    // `ssl_context = (cert, key) if ssl_cert_file else None` (click requires both together).
    let ssl = inv.str("ssl_cert_file").zip(inv.str("ssl_key_file"));
    let scheme = if ssl.is_some() { "https" } else { "http" };
    for r in &api.routes {
        tracing::info!(
            "Mounting {} at {scheme}://{host}:{port}{} [{}]",
            r.function_name.as_deref().unwrap_or("None"),
            r.path,
            r.methods.join(", ")
        );
    }
    tracing::info!("{BROWSE}");
    let listener = match sam_local::http_server::bind(host, port).await {
        Ok(l) => l,
        Err(LocalError::Io(e)) if e.kind() == std::io::ErrorKind::AddrInUse => {
            eprintln!("Address already in use\nPort {port} is in use by another program. Either identify and stop that program, or start the server with a different port.");
            return Err(CmdError::Exit(1));
        }
        Err(e) => return Err(local_error(e)),
    };
    let bound = listener.local_addr()?.port();
    // werkzeug loads the certificate and key once the socket is bound.
    let tls = match ssl {
        Some((cert, key)) => Some(
            sam_local::http_server::load_tls(Path::new(cert), Path::new(key))
                .map_err(local_error)?,
        ),
        None => None,
    };
    // werkzeug's banner through samcli's timestamped handler, written directly (the tracing
    // formatter escapes ANSI codes).
    eprintln!(
        "{} \u{1b}[31m\u{1b}[1mWARNING: This is a development server. Do not use it in a production deployment. Use a production WSGI server instead.\u{1b}[0m\n * Running on {scheme}://{host}:{bound}",
        log_time()
    );
    eprintln!("{} \u{1b}[33mPress CTRL+C to quit\u{1b}[0m", log_time());
    let service = Arc::new(ApiService::new(api, runner, static_dir, bound));
    let (tx, rx) = tokio::sync::oneshot::channel::<Stop>();
    let stop_signal = wait_for_stop();
    let signals = tokio::spawn(async move {
        let _ = tx.send(stop_signal.await);
    });
    let mut rx = rx;
    let stop_flag = Arc::new(std::sync::Mutex::new(None));
    let flag = stop_flag.clone();
    let shutdown = async move {
        if let Ok(s) = (&mut rx).await {
            if let Ok(mut f) = flag.lock() {
                *f = Some(s);
            }
        }
    };
    let svc = service.clone();
    sam_local::http_server::serve_with(
        listener,
        tls,
        move |req| {
            let svc = svc.clone();
            async move { svc.handle(req).await }
        },
        shutdown,
    )
    .await
    .map_err(local_error)?;
    signals.abort();
    let stop = stop_flag.lock().ok().and_then(|mut f| f.take());
    Ok(stop.unwrap_or(Stop::Interrupt))
}

/// Server-level Ctrl-C / SIGTERM (upstream: werkzeug's `serve_forever` returns on
/// KeyboardInterrupt; SIGTERM raises `ProcessSigTermException`, which exits quietly).
/// The handlers are installed when this is called, before the server starts.
fn wait_for_stop() -> impl std::future::Future<Output = Stop> + Send {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let streams = (
            signal(SignalKind::interrupt()),
            signal(SignalKind::terminate()),
        );
        async move {
            match streams {
                (Ok(mut int), Ok(mut term)) => tokio::select! {
                    _ = int.recv() => Stop::Interrupt,
                    _ = term.recv() => Stop::Terminate,
                },
                _ => std::future::pending().await,
            }
        }
    }
    #[cfg(not(unix))]
    async {
        match tokio::signal::ctrl_c().await {
            Ok(()) => Stop::Interrupt,
            Err(_) => std::future::pending().await,
        }
    }
}
