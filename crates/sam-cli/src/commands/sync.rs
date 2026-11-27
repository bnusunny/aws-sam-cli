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
use sam_local::providers::{self, StackOptions};

use super::{common, types, user, CmdError, CmdResult};

mod watch;
use crate::params::Invocation;

/// `DEFAULT_BUILD_DIR` / `DEFAULT_BUILD_DIR_WITH_AUTO_DEPENDENCY_LAYER`.
const DEFAULT_BUILD_DIR: &str = ".aws-sam/build";
const ADL_BUILD_DIR: &str = ".aws-sam/auto-dependency-layer";

/// This run's build dir (the dependency layer one once `sync` has chosen it).
static BUILD_DIR: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

/// The stack the dependency layers are named after (set with the dependency layer build).
static ADL_STACK: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn build_dir() -> &'static str {
    BUILD_DIR.get().copied().unwrap_or(DEFAULT_BUILD_DIR)
}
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

/// `WEB_FUNCTION_WATCH_NOTE`.
const WEB_FUNCTION_WATCH_NOTE: &str =
    "Web Function code isn't watched; code changes are deployed with the next infrastructure sync.";

/// `template_file_has_local_web_functions`: a Web Function with local code in the template
/// or a nested stack; false when the stacks do not load.
fn has_local_web_functions(inv: &Invocation, template: &Path) -> bool {
    providers::get_stacks_with_language_extensions(
        template,
        &StackOptions::default(),
        super::language_extensions_enabled(inv),
    )
    .is_ok_and(|(stacks, _)| {
        stacks
            .iter()
            .any(|s| sam_deploy::web_function_code_bucket::has_local_web_functions(&s.resources()))
    })
}

/// What the interrupted sync leaves behind (`SyncContext.__exit__`, the
/// `tempfile_platform_independent` cleanup).
#[derive(Default)]
pub(crate) struct Cleanup {
    pub state: Option<dsync::SyncState>,
    pub packaged: Option<PathBuf>,
    /// `WatchManager.start` is running: Ctrl-C stops the watch (exit 0).
    pub watching: bool,
    /// The last infra build's result (`BuildContext.build_result`).
    pub build_result: Option<sam_deploy::sync_flows::BuildResult>,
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
    // click converts `--watch-exclude` before the command runs.
    watch::watch_exclude(inv)?;
    let template_str = template.display().to_string();

    if inv.flag("watch") && has_local_web_functions(inv, &template) {
        // Each Web Function code change creates a revision, so it isn't watched.
        eprintln!("\x1b[33m{WEB_FUNCTION_WATCH_NOTE}\x1b[0m");
    }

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
        None if cleanup.watching => {
            // `WatchManager.start`: Ctrl-C stops the watch; the context managers on the way
            // out clean the temp template and write sync.toml, and the command succeeds.
            eprintln!("\x1b[36mShutting down sync watch...\x1b[0m");
            if let Some(p) = cleanup.packaged.take() {
                let _ = std::fs::remove_file(p);
            }
            eprintln!("\x1b[32mSync watch stopped.\x1b[0m");
            if let Some(st) = &cleanup.state {
                let _ = st.write(Path::new(STATE_PATH));
            }
            Ok(())
        }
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
    let aws = common::aws(inv).await;
    let cfn: Arc<dyn sam_common::aws::cloudformation::CloudFormationApi> = aws.cfn.clone();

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
    // Note: ADL with use-container is not supported yet (upstream's note).
    if inv.flag("use_container") && dependency_layer {
        eprintln!("Note: Automatic Dependency Layer is not yet supported with use-container.             sam sync will be run without Automatic Dependency Layer.");
        dependency_layer = false;
    }
    // `BuildContext.__enter__` (`set_up`): with --use-container the container runtime must
    // answer before anything is built.
    if inv.flag("use_container") && !docker_reachable().await {
        return Err(user(
            "Running AWS SAM projects locally requires a container runtime. Do you have Docker or Finch installed and running?",
        ));
    }
    if dependency_layer {
        let _ = ADL_STACK.set(stack_name.to_owned());
    }
    let _ = BUILD_DIR.set(if dependency_layer {
        ADL_BUILD_DIR
    } else {
        DEFAULT_BUILD_DIR
    });
    if !inv.flag("code") {
        refuse_template_modes(inv, template)?;
    }

    // SyncContext.__enter__: the previous `.aws-sam/sync.toml`; a changed dependency-layer
    // setting cleans the build, cache and dependencies folders.
    let state_path = Path::new(STATE_PATH);
    let state = match dsync::SyncState::read(state_path) {
        Some(prev) => {
            if prev.dependency_layer != dependency_layer {
                for d in [build_dir(), ".aws-sam/cache", ".aws-sam/deps"] {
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

    if inv.flag("watch") {
        return watch::run(
            inv,
            template,
            stack_name,
            &s3_bucket,
            &aws,
            cleanup,
            dependency_layer,
        )
        .await;
    }
    if inv.flag("code") {
        let ids = (!resource_args(inv, "resource_id").is_empty()
            || !resource_args(inv, "resource").is_empty())
        .then(|| {
            (
                resource_args(inv, "resource_id"),
                resource_args(inv, "resource"),
            )
        });
        let result = code_sync_run(
            inv, template, stack_name, &s3_bucket, &aws, state, ids, None,
        )
        .await;
        let _ = state.write(state_path);
        return result;
    }

    let result = infra_round(inv, template, stack_name, &s3_bucket, &aws, cleanup, true).await;
    let state = cleanup.state.as_mut().expect("sync state");
    let result = match result {
        Ok(InfraOutcome {
            executed: false,
            code_sync,
        }) if !code_sync.is_empty() => {
            // `do_cli`: the resources whose code changed are code synced from the infra
            // build's artifacts (`use_built_resources=True`).
            eprintln!("Queuing up code sync for the resources that require an update");
            let prebuilt = cleanup.build_result.take().unwrap_or_default();
            code_sync_run(
                inv,
                template,
                stack_name,
                &s3_bucket,
                &aws,
                state,
                Some((code_sync, Vec::new())),
                Some(prebuilt),
            )
            .await
        }
        Ok(_) => Ok(()),
        Err(e) => Err(e),
    };
    // SyncContext.__exit__.
    let _ = state.write(state_path);
    result
}

/// `InfraSyncResult`.
pub(crate) struct InfraOutcome {
    pub executed: bool,
    pub code_sync: Vec<String>,
}

/// `InfraSyncExecutor.execute_infra_sync(first_sync)`: build, package to a temp template,
/// (auto-skip), deploy. The sync state is `cleanup.state`; the temp template is removed
/// when done.
pub(crate) async fn infra_round(
    inv: &Invocation,
    template: &Path,
    stack_name: &str,
    s3_bucket: &str,
    aws: &common::Aws,
    cleanup: &mut Cleanup,
    first_sync: bool,
) -> CmdResult<InfraOutcome> {
    let console = sam_deploy::Console::live();
    let state_path = Path::new(STATE_PATH);
    let built = build(inv, template).await;
    if built.is_err() {
        if let Some(st) = &cleanup.state {
            let _ = st.write(state_path);
        }
    }
    // `self._build_result`: the queued code sync uses these artifacts.
    cleanup.build_result = Some(built?);
    console.echo("\nBuild Succeeded");

    let tmp = tempfile::Builder::new()
        .prefix("tmp")
        .rand_bytes(8)
        .tempfile()?;
    let (_, tmp_path) = tmp.keep().map_err(|e| user(e.to_string()))?;
    cleanup.packaged = Some(tmp_path.clone());
    let tmp_str = tmp_path.display().to_string();
    let state = cleanup.state.as_mut().expect("sync state");
    let result = infra_sync(
        inv,
        stack_name,
        s3_bucket,
        &tmp_str,
        common::region(inv),
        aws,
        aws.cfn.clone(),
        state,
        &console,
        first_sync,
    )
    .await;
    let _ = std::fs::remove_file(&tmp_path);
    cleanup.packaged = None;
    result
}

/// Template input modes sync does not port (see the module doc), refused before anything
/// is built or uploaded. A template that does not load is left to the build's error.
fn refuse_template_modes(inv: &Invocation, template: &Path) -> CmdResult {
    let overrides = common::parameter_overrides(inv)?;
    let Ok((stacks, _remote)) = providers::get_stacks_with_language_extensions(
        template,
        &StackOptions {
            parameter_overrides: common::overrides_map(&overrides),
            ..Default::default()
        },
        super::language_extensions_enabled(inv),
    ) else {
        return Ok(());
    };
    if stacks.iter().any(|s| !s.is_root()) {
        return Err(not_implemented(
            "sam sync for nested stacks (AWS::Serverless::Application / AWS::CloudFormation::Stack)",
        ));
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
    first_sync: bool,
) -> CmdResult<InfraOutcome> {
    let image_repositories = types::image_repositories(inv.get("image_repositories"))
        .map_err(|m| common::bad_parameter(inv, "image_repositories", &m))?;
    let popts = sam_deploy::PackageOptions {
        template_file: Path::new(build_dir())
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
        language_extensions: super::language_extensions_enabled(inv),
        parameter_overrides: common::overrides_map(&common::parameter_overrides(inv)?),
        // Web Function code goes to this stack's code bucket.
        web_function_stack_name: inv
            .str("s3_bucket")
            .filter(|b| !b.is_empty())
            .is_none()
            .then(|| stack_name.to_owned()),
        ..Default::default()
    };
    let package_clients = || sam_deploy::package::Clients {
        s3: aws.s3.clone(),
        ecr: Some(aws.ecr.clone()),
        // `PackageContext(no_progressbar=True)`.
        docker: Some(Arc::new(super::image_push::DockerImageClient::new(true))),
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
    if inv.flag("skip_deploy_sync") && first_sync && days <= dsync::AUTO_INFRA_SYNC_DAYS {
        let built = Path::new(build_dir()).join("template.yaml");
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
                eprintln!("Template hasn't been changed since last deployment, skipping infra sync...");
                return Ok(InfraOutcome {
                    executed: false,
                    code_sync: code_sync_resources,
                });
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
    Ok(InfraOutcome {
        executed: true,
        code_sync: Vec::new(),
    })
}

/// `ContainerManager.is_docker_reachable`.
async fn docker_reachable() -> bool {
    match bollard::Docker::connect_with_local_defaults() {
        Ok(d) => d.ping().await.is_ok(),
        Err(_) => false,
    }
}

/// A multiple option's values (`--resource-id`, `--resource`).
fn resource_args(inv: &Invocation, key: &str) -> Vec<String> {
    match inv.get(key) {
        Value::Array(a) => a
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        Value::String(s) if !s.is_empty() => vec![s.clone()],
        _ => Vec::new(),
    }
}

/// `execute_code_sync`: a flow per resource (`ids`: the given resource ids and types, else
/// every resource), run with the default exception handler. `prebuilt`: the infra build's
/// artifacts (`use_built_resources`).
#[allow(clippy::too_many_arguments)]
async fn code_sync_run(
    inv: &Invocation,
    template: &Path,
    stack_name: &str,
    s3_bucket: &str,
    aws: &common::Aws,
    state: &mut dsync::SyncState,
    ids: Option<(Vec<String>, Vec<String>)>,
    prebuilt: Option<sam_deploy::sync_flows::BuildResult>,
) -> CmdResult {
    use sam_deploy::sync_flows as flows;
    let mut ctx = flow_context(
        inv,
        template,
        stack_name,
        s3_bucket,
        aws,
        std::mem::take(state),
        prebuilt,
    )
    .await?;
    let resource_ids = match &ids {
        Some((ids, types)) => flows::unique_resource_ids(&ctx.stacks, ids, types),
        None => flows::all_resource_ids(&ctx.stacks),
    };
    let result = flows::execute_code_sync(&mut ctx, &resource_ids, ADL_STACK.get().is_some()).await;
    *state = std::mem::take(&mut ctx.state);
    flow_result(result)
}

/// A flow error at the command boundary.
pub(crate) fn flow_result(r: Result<(), sam_deploy::sync_flows::FlowError>) -> CmdResult {
    use sam_deploy::sync_flows::FlowError;
    match r {
        Ok(()) => Ok(()),
        Err(FlowError::BuildExit(c)) => Err(CmdError::Exit(c)),
        Err(FlowError::Other(m)) => Err(user(m)),
        Err(e) => Err(user(e.to_string())),
    }
}

/// `SyncFlowFactory` + `load_physical_id_mapping`: the flows' context for the template's
/// stacks and the deployed stack's physical ids (the stack must exist).
pub(crate) async fn flow_context(
    inv: &Invocation,
    template: &Path,
    stack_name: &str,
    s3_bucket: &str,
    aws: &common::Aws,
    state: dsync::SyncState,
    prebuilt: Option<sam_deploy::sync_flows::BuildResult>,
) -> CmdResult<sam_deploy::sync_flows::Context> {
    use sam_deploy::sync_flows as flows;
    let overrides = common::parameter_overrides(inv)?;
    let (stacks, _remote) = providers::get_stacks_with_language_extensions(
        template,
        &StackOptions {
            parameter_overrides: common::overrides_map(&overrides),
            ..Default::default()
        },
        super::language_extensions_enabled(inv),
    )
    .map_err(|e| user(e.to_string()))?;
    // `SyncFlowFactory.load_physical_id_mapping`: the stack must exist; any other error
    // is raised as is.
    let client = dsync::sdk_cloudformation(Some(aws.region.clone()), common::profile(inv)).await;
    let physical = match dsync::stack_resource_ids(&client, stack_name).await {
        Ok(Some(m)) => m.into_iter().collect(),
        Ok(None) => {
            return Err(user(format!(
                "Invalid --stack-name parameter. Stack with id '{stack_name}' does not exist"
            )));
        }
        Err(e) => return Err(user(e)),
    };
    let s3 = sam_deploy::uploaders::S3Uploader {
        kms_key_id: inv.str("kms_key_id").map(str::to_owned),
        force_upload: true,
        ..sam_deploy::uploaders::S3Uploader::new(
            aws.s3.clone(),
            Some(s3_bucket.to_owned()),
            inv.str("s3_prefix").map(str::to_owned),
            sam_deploy::Console::live(),
        )
    };
    let clients = flows::Clients::load(
        Some(aws.region.clone()),
        common::profile(inv),
        s3,
        Some(aws.ecr.clone() as Arc<_>),
        // `ImageFunctionSyncFlow`'s `ECRUploader(..., no_progressbar=False)`.
        Some(Arc::new(super::image_push::DockerImageClient::new(false)) as Arc<_>),
    )
    .await;
    let build_args = build_args(inv)?;
    let build_template = template.to_path_buf();
    // `ImageFunctionSyncFlow._build_resources_from_scratch` builds with `cached=False`
    // (the Zip function and layer flows with `cached=True`).
    let image_functions: std::collections::HashSet<String> =
        sam_local::providers::FunctionProvider::new(stacks.clone())
            .map(|p| {
                p.get_all()
                    .iter()
                    .filter(|f| f.packagetype == providers::IMAGE)
                    .map(|f| f.full_path())
                    .collect()
            })
            .unwrap_or_default();
    let build: flows::BuildFn = Arc::new(move |id: String| {
        let mut args = build_args.clone();
        if image_functions.contains(&id) {
            args.retain(|a| a != "--cached");
        }
        let template = build_template.clone();
        Box::pin(async move {
            let mut a = vec![id.clone()];
            a.extend(args);
            match build_child(&template, &a).await {
                Ok(r) => Ok(r),
                Err(CmdError::Exit(c)) => Err(flows::FlowError::BuildExit(c)),
                Err(CmdError::Sam(e)) => Err(flows::FlowError::Other(e.to_string())),
                Err(CmdError::Usage(m)) => Err(flows::FlowError::Other(m)),
            }
        })
    });
    let image_repositories = types::image_repositories(inv.get("image_repositories"))
        .map_err(|m| common::bad_parameter(inv, "image_repositories", &m))?
        .into_iter()
        .collect();
    Ok(flows::Context {
        clients,
        stacks,
        physical,
        stack_name: stack_name.to_owned(),
        s3_bucket: Some(s3_bucket.to_owned()),
        image_repository: inv.str("image_repository").map(str::to_owned),
        image_repositories,
        base_dir: inv.str("base_dir").map(PathBuf::from),
        build,
        prebuilt,
        build_dir: common::abspath(Path::new(build_dir())),
        state,
    })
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
async fn build(
    inv: &Invocation,
    template: &Path,
) -> CmdResult<sam_deploy::sync_flows::BuildResult> {
    build_child(template, &build_args(inv)?).await
}

/// The child build's options (after the template), from sync's own.
fn build_args(inv: &Invocation) -> CmdResult<Vec<String>> {
    let mut a: Vec<String> = Vec::new();
    if let Some(b) = inv.str("base_dir") {
        a.extend(["--base-dir".into(), b.to_owned()]);
    }
    let overrides = common::parameter_overrides(inv)?;
    if !overrides.is_empty() {
        a.push("--parameter-overrides".into());
        for (k, v) in &overrides {
            a.push(format!("ParameterKey={k},ParameterValue={v}"));
        }
    }
    if let Some(r) = inv.str("region") {
        a.extend(["--region".into(), r.to_owned()]);
    }
    if let Some(p) = inv.str("profile") {
        a.extend(["--profile".into(), p.to_owned()]);
    }
    if inv.flag("build_in_source") {
        a.push("--build-in-source".into());
    }
    if inv.flag("use_container") {
        a.push("--use-container".into());
        if let Some(f) = inv.str("container_env_var_file") {
            a.extend(["--container-env-var-file".into(), f.to_owned()]);
        }
        for i in resource_args(inv, "build_image") {
            a.extend(["--build-image".into(), i]);
        }
    }
    if inv.flag("debug") {
        a.push("--debug".into());
    }
    // `--language-extensions/--no-language-extensions` (unset: the environment variable,
    // which the child reads too).
    match inv.get("language_extensions").as_bool() {
        Some(true) => a.push("--language-extensions".into()),
        Some(false) => a.push("--no-language-extensions".into()),
        None => {}
    }
    if build_dir() == ADL_BUILD_DIR {
        // The dependency layer build: dependencies kept out of the artifacts.
        a.extend(["--build-dir".into(), ADL_BUILD_DIR.into()]);
    }
    // `BuildContext(cached=True)`: sync's builds are always cached.
    a.push("--cached".into());
    // The child must not pick up `[*.build.parameters]` from samconfig: sync's own
    // section already resolved everything above.
    a.extend(["--config-env".into(), "__sam_sync_build__".into()]);
    Ok(a)
}

/// `sam build --template-file <template> <args>` in a child process; its stdout is printed
/// only when it fails. Returns the build's result, which the child writes to a temp file.
async fn build_child(
    template: &Path,
    args: &[String],
) -> CmdResult<sam_deploy::sync_flows::BuildResult> {
    let exe = std::env::current_exe()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("build").arg("--template-file").arg(template);
    cmd.args(args);
    let result_file = tempfile::Builder::new()
        .prefix("tmp")
        .rand_bytes(8)
        .tempfile()?;
    cmd.env(super::build::SYNC_BUILD_RESULT_ENV, result_file.path());
    if let Some(stack) = ADL_STACK.get() {
        // `create_auto_dependency_layer` for this stack (read by `sam build` only).
        cmd.env("SAM_RS_SYNC_ADL_STACK", stack);
    }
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
        let text = std::fs::read_to_string(result_file.path())?;
        return serde_json::from_str(&text)
            .map_err(|e| user(format!("sam build wrote no build result: {e}")));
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
