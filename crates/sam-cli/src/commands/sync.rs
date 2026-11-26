//! `sam sync --no-watch` (`samcli/commands/sync/command.py` `do_cli`, infra path of
//! `samcli/lib/sync/infra_sync_executor.py`): the dev-stack confirmation, then build ->
//! package -> direct `CreateStack` / `UpdateStack` (`sam_deploy::sync`).
//!
//! The build is `sam build` itself (this binary's `build` command in a child process, whose
//! stdout success banner is replaced by sync's bare "Build Succeeded"); packaging is
//! `sam_deploy::package`.
//!
//! shortcut (r7): not ported, refused with "not implemented" (exit 2), never ignored:
//! - `--watch` and `--code` against an existing stack (the code sync flows: Lambda
//!   `UpdateFunctionCode`, API Gateway, Step Functions);
//! - the auto dependency layer (`--dependency-layer`, the default): pass
//!   `--no-dependency-layer`;
//! - `--use-container`, and the "template unchanged, code changed" auto-skip that queues
//!   code syncs;
//! - `PackageType: Image` functions (with or without `--image-repository`), local nested
//!   stacks (`AWS::Serverless::Application` / `AWS::CloudFormation::Stack`), and local
//!   `AWS::Serverless::WebFunction` code without `--s3-bucket` (upstream creates a per-stack
//!   Web Function code bucket, `manage_web_function_code_bucket`).
//!
//! Ctrl-C (SIGINT) is handled as upstream's click main does: the packaged temp template is
//! removed, `.aws-sam/sync.toml` is written once the sync state has been read
//! (`SyncContext.__exit__`), the build child is killed, and `Aborted!` exits 1.
//!
//! Built without `cached=True` (no `.aws-sam/cache` / `.aws-sam/deps`), so stderr's
//! build log lines differ from upstream's cached-build lines; artifacts are the same.

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;

use sam_deploy::sync::{self as dsync, SYNC_CONFIRMATION_TEXT, SYNC_INFO_TEXT};
use sam_local::providers::{self, FunctionProvider, StackOptions};

use super::{common, types, user, CmdError, CmdResult};
use crate::params::Invocation;

const BUILD_DIR: &str = ".aws-sam/build";
const STATE_PATH: &str = ".aws-sam/sync.toml";
/// `SYNC_FLOW_THRESHOLD`.
const SYNC_FLOW_THRESHOLD: usize = 50;

fn not_implemented(what: &str) -> CmdError {
    CmdError::Sam(sam_common::Error::NotImplemented(what.into()))
}

/// SIGINT, listened for from the start of the command (so it never kills the process
/// half-way): `wait` resolves once Ctrl-C was pressed.
struct Interrupt(tokio::sync::watch::Receiver<bool>);

impl Interrupt {
    fn listen() -> Self {
        let (tx, rx) = tokio::sync::watch::channel(false);
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            // Registered here, before the first await, not when the task first runs.
            if let Ok(mut s) = signal(SignalKind::interrupt()) {
                tokio::spawn(async move {
                    if s.recv().await.is_some() {
                        let _ = tx.send(true);
                    }
                });
            }
        }
        #[cfg(not(unix))]
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                let _ = tx.send(true);
            }
        });
        Interrupt(rx)
    }

    async fn wait(&self) {
        let mut rx = self.0.clone();
        if rx.wait_for(|v| *v).await.is_err() {
            // No listener (signal setup failed): never resolves.
            std::future::pending::<()>().await;
        }
    }
}

/// What the interrupted sync leaves behind (`SyncContext.__exit__`, the
/// `tempfile_platform_independent` cleanup).
#[derive(Default)]
struct Cleanup {
    state: Option<dsync::SyncState>,
    packaged: Option<PathBuf>,
}

pub async fn run(inv: &Invocation) -> CmdResult {
    let interrupt = Interrupt::listen();
    let template = common::template_file(inv, false);
    let Some(stack_name) = inv
        .str("stack_name")
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        return Err(CmdError::Usage("Missing option '--stack-name'.".into()));
    };
    if inv.flag("watch") {
        return Err(not_implemented("sam sync --watch"));
    }
    let template_str = template.display().to_string();

    // GlobalConfig accelerate opt-in.
    let config_dir = dsync::global_config_dir();
    if !dsync::is_accelerate_opt_in_stack(&config_dir, &template_str, &stack_name) {
        let text = format!("{SYNC_INFO_TEXT}{SYNC_CONFIRMATION_TEXT}");
        // click.confirm: Ctrl-C at the prompt is click's `Abort`, like end of input.
        let answer = tokio::select! {
            r = tokio::task::spawn_blocking(move || confirm(&text)) => {
                r.map_err(|e| user(e.to_string()))??
            }
            _ = interrupt.wait() => {
                eprintln!("Aborted!");
                return Err(CmdError::Exit(1));
            }
        };
        if !answer {
            return Ok(());
        }
        dsync::set_accelerate_opt_in_stack(&config_dir, &template_str, &stack_name);
    } else {
        eprintln!("\x1b[33m{SYNC_INFO_TEXT}\x1b[0m");
    }

    let mut cleanup = Cleanup::default();
    let outcome = {
        let fut = sync(inv, &template, &stack_name, &mut cleanup);
        tokio::pin!(fut);
        tokio::select! {
            r = &mut fut => Some(r),
            _ = interrupt.wait() => None,
        }
    };
    match outcome {
        Some(r) => r,
        None => {
            // click main: KeyboardInterrupt -> `echo()` + `Abort` -> "Aborted!", exit 1; the
            // context managers on the way out clean the temp template and write sync.toml.
            if let Some(p) = cleanup.packaged.take() {
                let _ = std::fs::remove_file(p);
            }
            if let Some(st) = &cleanup.state {
                let _ = st.write(Path::new(STATE_PATH));
            }
            eprintln!("\nAborted!");
            Err(CmdError::Exit(1))
        }
    }
}

/// Everything after the confirmation, interruptible at any await.
async fn sync(
    inv: &Invocation,
    template: &Path,
    stack_name: &str,
    cleanup: &mut Cleanup,
) -> CmdResult {
    let console = sam_deploy::Console::live();
    let region = common::region(inv);
    let aws = common::aws(inv).await;
    let cfn: Arc<dyn sam_common::aws::cloudformation::CloudFormationApi> = aws.cfn.clone();

    if inv.flag("code") {
        // `SyncFlowFactory.load_physical_id_mapping`: the stack must exist; any other
        // error is raised as is.
        let client =
            dsync::sdk_cloudformation(Some(aws.region.clone()), common::profile(inv)).await;
        match dsync::stack_resource_ids(&client, stack_name).await {
            Ok(Some(_)) => {}
            Ok(None) => {
                return Err(user(format!(
                    "Invalid --stack-name parameter. Stack with id '{stack_name}' does not exist"
                )));
            }
            Err(e) => return Err(user(e)),
        }
        return Err(not_implemented("sam sync --code (code sync flows)"));
    }
    refuse_template_modes(inv, template)?;

    let s3_bucket = match inv.str("s3_bucket").filter(|s| !s.is_empty()) {
        Some(b) => b.to_owned(),
        None => {
            sam_deploy::bootstrap::manage_stack(cfn.as_ref(), &console, &dsync::global_config_dir())
                .await
                .map_err(common::deploy_error)?
        }
    };

    let mut dependency_layer = inv.flag("dependency_layer");
    if dependency_layer && esbuild_configured(template) {
        console.echo("esbuild is configured, disabling auto dependency layer.");
        dependency_layer = false;
    }
    if inv.flag("use_container") {
        return Err(not_implemented("sam sync --use-container"));
    }
    if dependency_layer {
        return Err(not_implemented(
            "sam sync with the auto dependency layer (pass --no-dependency-layer)",
        ));
    }

    // SyncContext.__enter__: the previous `.aws-sam/sync.toml`; a changed dependency-layer
    // setting cleans the build, cache and dependencies folders.
    let state_path = Path::new(STATE_PATH);
    let state = match dsync::SyncState::read(state_path) {
        Some(prev) => {
            if prev.dependency_layer != dependency_layer {
                for d in [BUILD_DIR, ".aws-sam/cache", ".aws-sam/deps"] {
                    let _ = std::fs::remove_dir_all(d);
                }
            }
            let mut st = prev;
            st.dependency_layer = dependency_layer;
            st
        }
        None => dsync::SyncState::new(dependency_layer),
    };
    let state = cleanup.state.insert(state);

    // InfraSyncExecutor.execute_infra_sync: build, package, (auto-skip), deploy.
    let built = build(inv, template).await;
    if built.is_err() {
        let _ = state.write(state_path);
    }
    built?;
    console.echo("\nBuild Succeeded");

    let tmp = tempfile::Builder::new()
        .prefix("tmp")
        .rand_bytes(8)
        .tempfile()?;
    let (_, tmp_path) = tmp.keep().map_err(|e| user(e.to_string()))?;
    cleanup.packaged = Some(tmp_path.clone());
    let tmp_str = tmp_path.display().to_string();
    let result = infra_sync(
        inv, stack_name, &s3_bucket, &tmp_str, region, &aws, cfn, state, &console,
    )
    .await;
    let _ = std::fs::remove_file(&tmp_path);
    cleanup.packaged = None;
    // SyncContext.__exit__.
    let _ = state.write(state_path);
    result
}

/// Template input modes sync does not port (see the module doc), refused before anything
/// is built or uploaded. A template that does not load is left to the build's error.
fn refuse_template_modes(inv: &Invocation, template: &Path) -> CmdResult {
    let overrides = common::parameter_overrides(inv)?;
    let Ok((stacks, _remote)) = providers::get_stacks(
        template,
        &StackOptions {
            parameter_overrides: common::overrides_map(&overrides),
            ..Default::default()
        },
    ) else {
        return Ok(());
    };
    if stacks.iter().any(|s| !s.is_root()) {
        return Err(not_implemented(
            "sam sync for nested stacks (AWS::Serverless::Application / AWS::CloudFormation::Stack)",
        ));
    }
    let web_function_code = stacks.iter().any(|s| {
        s.resources().values().any(|r| {
            r.get("Type").and_then(Value::as_str) == Some("AWS::Serverless::WebFunction")
                && match r.get("Properties").and_then(|p| p.get("CodeUri")) {
                    Some(Value::String(u)) => !u.starts_with("s3://"),
                    Some(_) => false,
                    None => true,
                }
        })
    });
    if web_function_code && inv.str("s3_bucket").filter(|s| !s.is_empty()).is_none() {
        return Err(not_implemented(
            "sam sync of AWS::Serverless::WebFunction code without --s3-bucket (the per-stack Web Function code bucket)",
        ));
    }
    if let Ok(provider) = FunctionProvider::new(stacks) {
        if provider.get_all().iter().any(|f| f.packagetype == "Image") {
            return Err(not_implemented(
                "sam sync for PackageType: Image functions (--image-repository / --image-repositories)",
            ));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn infra_sync(
    inv: &Invocation,
    stack_name: &str,
    s3_bucket: &str,
    packaged: &str,
    region: Option<String>,
    aws: &common::Aws,
    cfn: Arc<dyn sam_common::aws::cloudformation::CloudFormationApi>,
    state: &mut dsync::SyncState,
    console: &sam_deploy::Console,
) -> CmdResult {
    let image_repositories = types::image_repositories(inv.get("image_repositories"))
        .map_err(|m| common::bad_parameter(inv, "image_repositories", &m))?;
    let popts = sam_deploy::PackageOptions {
        template_file: Path::new(BUILD_DIR)
            .join("template.yaml")
            .display()
            .to_string(),
        s3_bucket: Some(s3_bucket.to_owned()),
        image_repository: inv.str("image_repository").map(str::to_owned),
        image_repositories: image_repositories.clone(),
        s3_prefix: inv.str("s3_prefix").map(str::to_owned),
        kms_key_id: inv.str("kms_key_id").map(str::to_owned),
        output_template_file: Some(packaged.to_owned()),
        use_json: false,
        force_upload: true,
        no_progressbar: true,
        metadata: types::metadata(inv.get("metadata"))
            .map_err(|m| common::bad_parameter(inv, "metadata", &m))?,
        region: region.clone(),
        on_deploy: false,
        ..Default::default()
    };
    let package_clients = || sam_deploy::package::Clients {
        s3: aws.s3.clone(),
        ecr: Some(aws.ecr.clone()),
        docker: None,
        cloudformation: Some(aws.cfn.clone() as Arc<_>),
        signer: None,
    };
    sam_deploy::package(&popts, &package_clients(), console)
        .await
        .map_err(common::deploy_error)?;

    let opts = dsync::InfraDeployOptions {
        template_file: packaged.to_owned(),
        stack_name: stack_name.to_owned(),
        s3_bucket: Some(s3_bucket.to_owned()),
        s3_prefix: inv.str("s3_prefix").map(str::to_owned),
        kms_key_id: inv.str("kms_key_id").map(str::to_owned),
        image_repository: inv.str("image_repository").map(str::to_owned),
        image_repositories,
        parameter_overrides: common::parameter_overrides(inv)?,
        capabilities: types::string_list(inv.get("capabilities")),
        role_arn: inv.str("role_arn").map(str::to_owned),
        notification_arns: types::string_list(inv.get("notification_arns")),
        tags: types::tags(inv.get("tags")).map_err(|m| common::bad_parameter(inv, "tags", &m))?,
        region: Some(region.unwrap_or_else(|| aws.region.clone())),
        express: inv.flag("express"),
        poll_delay: dsync::poll_delay_from_env(),
    };
    let clients = dsync::SyncClients {
        package: package_clients(),
        cloudformation: cfn,
        sdk_cloudformation: dsync::sdk_cloudformation(
            Some(aws.region.clone()),
            common::profile(inv),
        )
        .await,
    };
    let days = state.days_since_last_infra_sync();
    if inv.flag("skip_deploy_sync") && days <= dsync::AUTO_INFRA_SYNC_DAYS {
        let built = Path::new(BUILD_DIR).join("template.yaml");
        match dsync::auto_skip_infra_sync(
            &clients,
            packaged,
            &built.display().to_string(),
            stack_name,
            &opts.parameter_overrides,
        )
        .await
        {
            dsync::AutoSkip::Skip {
                code_sync_resources,
            } if code_sync_resources.len() < SYNC_FLOW_THRESHOLD => {
                if code_sync_resources.is_empty() {
                    eprintln!("Template hasn't been changed since last deployment, skipping infra sync...");
                    return Ok(());
                }
                return Err(not_implemented(&format!(
                    "sam sync code sync of {}",
                    code_sync_resources.join(", ")
                )));
            }
            dsync::AutoSkip::Skip { .. } => eprintln!(
                "The number of resources that needs an update exceeds {SYNC_FLOW_THRESHOLD}, an infra sync will be executed for an CloudFormation deployment to improve performance"
            ),
            dsync::AutoSkip::InfraSync => {}
        }
    }
    if days > dsync::AUTO_INFRA_SYNC_DAYS {
        eprintln!(
            "Infrastructure Sync hasn't been run in the last {} days, sam sync will be queuing up the stack deployment to minimize the drift in CloudFormation.",
            dsync::AUTO_INFRA_SYNC_DAYS
        );
    }
    dsync::deploy_infra(&opts, &clients, console)
        .await
        .map_err(common::deploy_error)?;
    state.update_infra_sync_time();
    Ok(())
}

/// `click.confirm(text, default=True)`: `y`/`yes`, `n`/`no`, empty is yes; end of input is
/// click's `Abort` (`Aborted!`, exit 1).
fn confirm(text: &str) -> CmdResult<bool> {
    use std::io::Write;
    let stdin = std::io::stdin();
    loop {
        print!("{text} [Y/n]: ");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        if stdin.lock().read_line(&mut line)? == 0 {
            eprintln!("Aborted!");
            return Err(CmdError::Exit(1));
        }
        match line.trim().to_lowercase().as_str() {
            "" | "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => eprintln!("Error: invalid input"),
        }
    }
}

/// `EsbuildBundlerManager.esbuild_configured()` for the root stack's functions.
fn esbuild_configured(template: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(template) else {
        return false;
    };
    let Ok(doc) = sam_template::yaml::load_template(&text, sam_template::yaml::LoadMode::Cli)
    else {
        return false;
    };
    doc.get("Resources")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .any(|(_, r)| {
            r.get("Metadata")
                .and_then(|m| m.get("BuildMethod"))
                .and_then(Value::as_str)
                == Some("esbuild")
        })
}

/// `BuildContext(...).run()` with `print_success_message=False`: `sam build` in a child
/// process (same binary), its stdout banner dropped on success.
async fn build(inv: &Invocation, template: &Path) -> CmdResult {
    let exe = std::env::current_exe()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("build").arg("--template-file").arg(template);
    if let Some(b) = inv.str("base_dir") {
        cmd.arg("--base-dir").arg(b);
    }
    let overrides = common::parameter_overrides(inv)?;
    if !overrides.is_empty() {
        cmd.arg("--parameter-overrides");
        for (k, v) in &overrides {
            cmd.arg(format!("ParameterKey={k},ParameterValue={v}"));
        }
    }
    if let Some(r) = inv.str("region") {
        cmd.arg("--region").arg(r);
    }
    if let Some(p) = inv.str("profile") {
        cmd.arg("--profile").arg(p);
    }
    if inv.flag("build_in_source") {
        cmd.arg("--build-in-source");
    }
    if inv.flag("debug") {
        cmd.arg("--debug");
    }
    // The child must not pick up `[*.build.parameters]` from samconfig: sync's own
    // section already resolved everything above.
    cmd.arg("--config-env").arg("__sam_sync_build__");
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit());
    let mut child = KillOnDrop(Some(cmd.spawn()?));
    let mut stdout = child.0.as_mut().and_then(|c| c.stdout.take());
    let reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = Vec::new();
        if let Some(s) = stdout.as_mut() {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    // Polled, not waited on: an interrupted sync drops this future, and with it the child.
    let status = loop {
        if let Some(st) = child
            .0
            .as_mut()
            .map(|c| c.try_wait())
            .transpose()?
            .flatten()
        {
            break st;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    child.0 = None;
    let out = reader.join().unwrap_or_default();
    if status.success() {
        return Ok(());
    }
    use std::io::Write;
    let _ = std::io::stdout().write_all(&out);
    Err(CmdError::Exit(status.code().unwrap_or(1)))
}

/// The build child, killed if the sync is interrupted while it runs (a terminal's Ctrl-C
/// reaches the whole process group; a SIGINT to sam alone must not leave it behind).
struct KillOnDrop(Option<std::process::Child>);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(c) = self.0.as_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}
