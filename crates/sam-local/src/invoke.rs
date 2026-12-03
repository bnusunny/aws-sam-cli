//! `sam local invoke` as a library call: [`local_invoke`], plus [`LocalLambdaRunner`] for
//! callers that invoke repeatedly (warm containers).
//!
//! Ports `samcli/commands/local/lib/local_lambda.py`, `samcli/local/lambdafn/runtime.py` and
//! the invoke parts of `samcli/commands/local/cli_common/invoke_context.py`.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bollard::Docker;
use serde_json::{Map, Value};

use crate::docker::{self, ContainerSpec, ImageRequest, LambdaContainer, LogSink};
use crate::durable::DurableEmulator;
use crate::env_vars::{self, AwsCreds};
use crate::runtime::{self, DebugOptions};
use crate::LocalError;
use sam_providers::{self as providers, Function, FunctionProvider, StackOptions, IMAGE, ZIP};

/// `samcli.lib.utils.invocation_type.REQUEST_RESPONSE`.
pub const REQUEST_RESPONSE: &str = "RequestResponse";
/// `samcli.lib.utils.invocation_type.EVENT`.
pub const EVENT: &str = "Event";

/// Upstream `MAX_DEBUG_TIMEOUT` (36000 s) replaces the function timeout while debugging.
pub const MAX_DEBUG_TIMEOUT: i64 = 36000;
const DEFAULT_TIMEOUT_SECONDS: i64 = 3;
const DEFAULT_MEMORY_MB: i64 = 128;

/// Warm container modes (`--warm-containers`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarmContainers {
    /// Create every function's container up front.
    Eager,
    /// Create a function's container on its first invoke, then keep it.
    Lazy,
}

/// Options of `sam local invoke` (one field per upstream flag that reaches the runtime).
/// `Default` gives upstream's defaults; `template_file` must be set.
#[derive(Debug, Clone)]
pub struct LocalInvokeOptions {
    /// `--template-file`.
    pub template_file: PathBuf,
    /// `FUNCTION_LOGICAL_ID`: logical id, function name or full path (`Stack/Fn`). `None`
    /// picks the only function in the template.
    pub function_identifier: Option<String>,
    /// Event JSON text (`--event`, already read; `-` handling is the caller's). `None` sends
    /// `{}` as upstream's `--no-event`.
    pub event: Option<String>,
    /// `--parameter-overrides`.
    pub parameter_overrides: Map<String, Value>,
    /// `--region`: becomes the `AWS::Region` global override and the container's
    /// `AWS_REGION`/`AWS_DEFAULT_REGION`, as upstream.
    pub region: Option<String>,
    /// `--profile`: only used to find the profile's `region` for the container (see
    /// [`env_vars::session_region`]); credentials still come from `aws_creds`.
    pub profile: Option<String>,
    /// `--env-vars` (JSON or .env).
    pub env_vars_file: Option<PathBuf>,
    /// `--debug-port`, `--debug-args`, `--debugger-path`, `--container-env-vars` (the file is
    /// read by [`read_container_env_vars`]).
    pub debug: DebugOptions,
    /// `--docker-volume-basedir`.
    pub docker_volume_basedir: Option<PathBuf>,
    /// `--log-file`: container output goes here instead of stderr.
    pub log_file: Option<PathBuf>,
    /// `--skip-pull-image`.
    pub skip_pull_image: bool,
    /// `--force-image-build`.
    pub force_image_build: bool,
    /// `--docker-network` (`host` is refused: it would bypass loopback-only publishing).
    pub docker_network: Option<String>,
    /// `--container-host` (default `localhost`).
    pub container_host: String,
    /// `--container-host-interface` (default `127.0.0.1`; must be loopback).
    pub container_host_interface: String,
    /// `--add-host host:ip` pairs.
    pub add_host: Vec<(String, String)>,
    /// `--container-dns`.
    pub container_dns: Vec<String>,
    /// `--invoke-image`: `image` (all functions) or `FunctionId=image`.
    pub invoke_images: Vec<String>,
    /// `--no-memory-limit`.
    pub no_memory_limit: bool,
    /// `--runtime`.
    pub runtime: Option<String>,
    /// `--tenant-id`.
    pub tenant_id: Option<String>,
    /// `AWS::AccountId` resolved by the caller (STS `GetCallerIdentity`); `None` keeps the
    /// default pseudo-parameter value.
    pub account_id: Option<String>,
    /// Credentials resolved by the caller from `--profile`; `None` -> upstream's dummy
    /// `defaultkey`/`defaultsecret`. sam-local never reads credentials itself. The region is
    /// `region`, else `aws_creds.region`, else the boto session region, else `us-east-1`.
    pub aws_creds: Option<AwsCreds>,
    /// Shell environment used for template variable overrides; `None` -> this process's env.
    pub shell_env: Option<BTreeMap<String, String>>,
    /// Directory with upstream's `aws-lambda-rie-<arch>`; else `$SAM_RS_RIE_DIR`, else the
    /// embedded copy (feature `bundled-rie`).
    pub rie_dir: Option<PathBuf>,
    /// Warm containers for [`LocalLambdaRunner`] (`local_invoke` always runs cold).
    pub warm_containers: Option<WarmContainers>,
    /// `--debug-function`: with warm containers only this function (logical id) runs with
    /// the debug options (upstream `DebugContext.debug_function`).
    pub debug_function: Option<String>,
    /// `--language-extensions` / `SAM_CLI_ENABLE_LANGUAGE_EXTENSIONS`, resolved by the
    /// caller: expand `AWS::LanguageExtensions` stacks before reading their functions.
    pub language_extensions: bool,
    /// `--shutdown`: `docker stop` each container (the SHUTDOWN event) before removing it;
    /// otherwise it is force-removed (upstream `ContainerManager.do_shutdown_event`).
    pub shutdown: bool,
    /// `--mount-symlinks`: bind-mount every top-level symlink of the code directory at its
    /// resolved target (by default only symlinks resolving to `node_modules` are).
    pub mount_symlinks: bool,
    /// `--layer-cache-basedir`: where layers referenced by ARN are cached (default
    /// `~/.aws-sam/layers-pkg`).
    pub layer_cache_basedir: Option<PathBuf>,
    /// `GetLayerVersion` for layers referenced by ARN, from the caller's session; `None`
    /// fails them with upstream's `Layers require credentials ...`.
    pub layer_fetcher: Option<crate::layers::LayerFetcher>,
    /// `--durable-execution-name` (durable functions only; start-lambda takes it per request
    /// from `X-Amz-Durable-Execution-Name`, see
    /// [`LocalLambdaRunner::set_durable_execution_name`]).
    pub durable_execution_name: Option<String>,
    /// `--no-watch`: with warm containers, do not watch code and templates for changes.
    pub no_watch: bool,
}

impl Default for LocalInvokeOptions {
    fn default() -> Self {
        LocalInvokeOptions {
            template_file: PathBuf::from("template.yaml"),
            function_identifier: None,
            event: None,
            parameter_overrides: Map::new(),
            region: None,
            profile: None,
            env_vars_file: None,
            debug: DebugOptions::default(),
            docker_volume_basedir: None,
            log_file: None,
            skip_pull_image: false,
            force_image_build: false,
            docker_network: None,
            container_host: "localhost".into(),
            container_host_interface: crate::DEFAULT_HOST.into(),
            add_host: Vec::new(),
            container_dns: Vec::new(),
            invoke_images: Vec::new(),
            no_memory_limit: false,
            runtime: None,
            tenant_id: None,
            account_id: None,
            aws_creds: None,
            shell_env: None,
            rie_dir: None,
            warm_containers: None,
            debug_function: None,
            language_extensions: false,
            shutdown: false,
            mount_symlinks: false,
            layer_cache_basedir: None,
            layer_fetcher: None,
            durable_execution_name: None,
            no_watch: false,
        }
    }
}

/// What one invoke produced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InvokeOutput {
    /// Exactly what upstream writes to stdout: the RIE body re-serialized with Python's
    /// `json.dumps(json.loads(body), ensure_ascii=False)` when it is JSON, else raw bytes.
    pub stdout: Vec<u8>,
    /// The function hit its timeout and was stopped (stdout is then empty).
    pub timed_out: bool,
    /// Full path of the invoked function.
    pub function: String,
    /// SIGINT/SIGTERM aborted the invoke; its containers were removed (stdout is empty).
    pub interrupted: bool,
    /// A durable function's execution ARN (the `X-Amz-Durable-Execution-Arn` header).
    pub durable_execution_arn: Option<String>,
}

/// Read a `--container-env-vars` JSON file into a flat string map.
pub fn read_container_env_vars(path: &Path) -> Result<BTreeMap<String, String>, LocalError> {
    let m = env_vars::read_env_vars_file(path)?;
    let mut out = BTreeMap::new();
    for (k, v) in m {
        match v {
            Value::Object(inner) => {
                out.extend(inner.into_iter().map(|(k, v)| (k, env_vars::stringify(&v))))
            }
            other => {
                out.insert(k, env_vars::stringify(&other));
            }
        }
    }
    Ok(out)
}

/// `sam local invoke`: build the overlay image, run the function once in a fresh container,
/// return its response, remove the container.
///
/// ```no_run
/// # async fn f() -> Result<(), sam_local::LocalError> {
/// let out = sam_local::local_invoke(sam_local::LocalInvokeOptions {
///     template_file: ".aws-sam/build/template.yaml".into(),
///     function_identifier: Some("HelloWorldFunction".into()),
///     event: Some(r#"{"key":"value"}"#.into()),
///     ..Default::default()
/// })
/// .await?;
/// std::io::Write::write_all(&mut std::io::stdout(), &out.stdout).unwrap();
/// # Ok(()) }
/// ```
pub async fn local_invoke(opts: LocalInvokeOptions) -> Result<InvokeOutput, LocalError> {
    let mut opts = opts;
    opts.warm_containers = None;
    let id = opts.function_identifier.clone();
    let event = opts.event.clone().unwrap_or_else(|| "{}".into());
    let mut runner = LocalLambdaRunner::new(opts).await?;
    let id = match id {
        Some(i) => i,
        None => runner.default_function()?,
    };
    let r = runner.invoke(&id, &event).await;
    runner.shutdown().await;
    r
}

/// A loaded template plus a Docker connection; invokes functions cold or warm.
pub struct LocalLambdaRunner {
    opts: LocalInvokeOptions,
    provider: FunctionProvider,
    docker: Docker,
    env_vars_file: Option<Map<String, Value>>,
    cwd: PathBuf,
    sink: LogSink,
    warm: HashMap<String, LambdaContainer>,
    /// Ids of every container created and not yet removed (removed on interrupt).
    live: Vec<String>,
    /// [`Self::invoke`] aborts on SIGINT/SIGTERM (off for servers, which own the signals).
    signal_abort: bool,
    /// Archive `CodeUri`s extracted for mounting (`_temp_uncompressed_paths_to_be_cleaned`),
    /// removed when the runner is dropped.
    unzipped: std::sync::Mutex<Vec<tempfile::TempDir>>,
    /// The durable functions emulator, started for the first durable function
    /// (`LambdaRuntime.get_or_create_emulator_container`) and stopped by [`Self::shutdown`].
    emulator: Option<DurableEmulator>,
    /// `DurableLambdaContainer._is_cli_context`: `sam local invoke` (summary and callback
    /// prompts on the terminal), not a start-api / start-lambda request.
    cli_context: bool,
    /// Durable `Event` invokes still polling their execution, with their cold container's id.
    durable_tasks: Vec<(tokio::task::JoinHandle<()>, Option<String>)>,
    /// Warm containers without `--no-watch`: the code and template watcher.
    watcher: Option<crate::watch::Watcher>,
    /// Per warm container, the function config it was created from
    /// (`_require_container_reloading`).
    warm_configs: HashMap<String, Function>,
}

/// The stacks' functions as `InvokeContext` loads them (`AWS::Region`/`AWS::AccountId`
/// global overrides, language extensions).
fn load_provider(opts: &LocalInvokeOptions) -> Result<FunctionProvider, LocalError> {
    let mut global = Map::new();
    if let Some(r) = &opts.region {
        global.insert("AWS::Region".into(), Value::String(r.clone()));
    }
    if let Some(a) = &opts.account_id {
        global.insert("AWS::AccountId".into(), Value::String(a.clone()));
    }
    let (stacks, _remote) = providers::get_stacks_with_language_extensions(
        &opts.template_file,
        &StackOptions {
            parameter_overrides: opts.parameter_overrides.clone(),
            global_parameter_overrides: global,
        },
        opts.language_extensions,
    )?;
    Ok(FunctionProvider::new(stacks)?)
}

/// `_require_container_reloading`: the fields of the function config whose change needs a new
/// warm container (the environment includes memory and timeout, as `EnvironmentVariables`).
fn same_container_config(a: &Function, b: &Function) -> bool {
    a.runtime == b.runtime
        && a.handler == b.handler
        && a.packagetype == b.packagetype
        && a.imageuri == b.imageuri
        && a.imageconfig == b.imageconfig
        && a.codeuri == b.codeuri
        && a.environment == b.environment
        && a.memory == b.memory
        && a.timeout == b.timeout
        && a.layers == b.layers
}

impl LocalLambdaRunner {
    /// Parse the template (and nested stacks), connect to Docker, and with
    /// `WarmContainers::Eager` start every function's container.
    pub async fn new(mut opts: LocalInvokeOptions) -> Result<Self, LocalError> {
        if opts.template_file.is_relative() {
            opts.template_file = std::env::current_dir()?.join(&opts.template_file);
        }
        let provider = load_provider(&opts)?;
        let env_vars_file = match &opts.env_vars_file {
            Some(p) => Some(env_vars::read_env_vars_file(p)?),
            None => None,
        };
        let cwd = match &opts.docker_volume_basedir {
            Some(b) => b.clone(),
            None => opts
                .template_file
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default(),
        };
        let sink: LogSink = match &opts.log_file {
            Some(p) => Arc::new(Mutex::new(Box::new(std::fs::File::create(p)?))),
            None => Arc::new(Mutex::new(Box::new(std::io::stderr()))),
        };
        docker::check_loopback(&opts.container_host_interface)?;
        let docker = docker::connect()?;
        // `InvokeContext.lambda_runtime` builds the warm runtime even for cold invokes, and
        // its `ImageObserver` validates the runtime again, unless warm with --no-watch.
        if !(opts.warm_containers.is_some() && opts.no_watch) {
            crate::engine::replay_admin_logs();
        }
        let watcher = (opts.warm_containers.is_some() && !opts.no_watch)
            .then(|| crate::watch::Watcher::start(docker.clone(), opts.shutdown));
        let mut me = LocalLambdaRunner {
            opts,
            provider,
            docker,
            env_vars_file,
            cwd,
            sink,
            warm: HashMap::new(),
            unzipped: Default::default(),
            live: Vec::new(),
            signal_abort: true,
            emulator: None,
            cli_context: true,
            durable_tasks: Vec::new(),
            watcher,
            warm_configs: HashMap::new(),
        };
        me.watch_templates();
        // InvokeContext.__enter__: with warm containers the debug options apply to one
        // function only; a single-function template picks it implicitly.
        if me.opts.warm_containers.is_some()
            && !me.opts.debug.debug_ports.is_empty()
            && me.opts.debug_function.is_none()
        {
            let all = me.provider.get_all();
            if all.len() == 1 {
                me.opts.debug_function = Some(all[0].name.clone());
            } else {
                tracing::info!("Warning: you supplied debugging options but you did not specify the --debug-function option. To specify which function you want to debug, please use the --debug-function <function-name>");
                me.opts.debug.debug_ports.clear();
            }
        }
        if me.opts.warm_containers == Some(WarmContainers::Eager) {
            let ids: Vec<String> = me
                .provider
                .get_all()
                .iter()
                .map(Function::full_path)
                .collect();
            tracing::info!("Initializing the lambda functions containers.");
            let started = std::time::Instant::now();
            for id in &ids {
                if let Err(e) = me.warm_container(id).await {
                    me.shutdown().await;
                    return Err(e);
                }
            }
            tracing::info!("Containers created. Waiting for readiness...");
            if ids.is_empty() {
                tracing::info!("No containers were created.");
            } else {
                tracing::info!("Waiting for {} containers to be running...", ids.len());
                tracing::info!(
                    "All {} containers running after {:.1} seconds",
                    ids.len(),
                    started.elapsed().as_secs_f64()
                );
                tracing::info!("All containers are ready.");
            }
        }
        Ok(me)
    }

    /// Whether [`Self::invoke`] aborts on SIGINT/SIGTERM (default on). A server that handles
    /// the signals itself turns it off so an in-flight invoke finishes, as upstream's worker
    /// threads do.
    pub fn set_signal_abort(&mut self, on: bool) {
        self.signal_abort = on;
    }

    /// Invokes come from start-api / start-lambda requests: a durable function's result is
    /// the invoke's stdout, and nothing is printed or prompted on the terminal.
    pub fn set_service_context(&mut self) {
        self.cli_context = false;
    }

    /// The durable execution name of the next invokes (`X-Amz-Durable-Execution-Name`).
    pub fn set_durable_execution_name(&mut self, name: Option<String>) {
        self.opts.durable_execution_name = name;
    }

    /// The tenant id sent with the next invokes (`X-Amz-Tenant-Id` per request in
    /// start-lambda and start-api; `--tenant-id` for local invoke).
    pub fn set_tenant_id(&mut self, tenant_id: Option<String>) {
        self.opts.tenant_id = tenant_id;
    }

    pub fn provider(&self) -> &FunctionProvider {
        &self.provider
    }

    fn watch_templates(&self) {
        if let Some(w) = &self.watcher {
            let locations: Vec<PathBuf> = self
                .provider
                .stacks
                .iter()
                .map(|s| PathBuf::from(&s.location))
                .collect();
            w.watch_templates(&locations);
        }
    }

    /// Apply what the code watcher saw (warm containers without `--no-watch`): forget the
    /// warm containers it removed, and reload the functions when a stack template changed
    /// (`RefreshableSamFunctionProvider`). Servers call it before looking a function up.
    pub fn refresh(&mut self) -> Result<(), LocalError> {
        let Some(w) = &self.watcher else {
            return Ok(());
        };
        for path in w.take_stale() {
            // The watcher already removed it.
            if let Some(c) = self.warm.remove(&path) {
                self.live.retain(|id| *id != c.id);
            }
            self.warm_configs.remove(&path);
        }
        if w.take_templates_changed() {
            tracing::debug!("A change got detected in one of the stack templates. Reload the lambda function resources");
            self.provider = load_provider(&self.opts)?;
            self.watch_templates();
        }
        Ok(())
    }

    /// `InvokeContext.function_identifier` when none was given.
    pub fn default_function(&self) -> Result<String, LocalError> {
        let all = self.provider.get_all();
        if all.len() == 1 {
            return Ok(all[0].name.clone());
        }
        let paths: Vec<String> = all.iter().map(Function::full_path).collect();
        Err(LocalError::User(format!(
            "You must provide a function logical ID when there are more than one functions in your template. Possible options in your template: {}",
            crate::py_repr(&Value::from(paths))
        )))
    }

    /// `LocalLambdaRunner.get_function`: find and validate the function and log
    /// `Invoking <handler> (<runtime>)` as upstream does there.
    pub fn get_function(&self, identifier: &str) -> Result<Function, LocalError> {
        self.get_function_as(identifier, identifier)
    }

    /// [`Self::get_function`] looking up `identifier` (already normalized from an ARN or
    /// alias) while naming `shown` (what the caller sent) in the not-found messages, as
    /// upstream's `get_function` does after `normalize_sam_function_identifier`.
    pub fn get_function_as(&self, identifier: &str, shown: &str) -> Result<Function, LocalError> {
        let f = self.lookup_as(identifier, shown)?;
        if f.packagetype == IMAGE {
            tracing::info!(
                "Invoking Container created from {}",
                f.imageuri.clone().unwrap_or_default()
            );
        } else {
            tracing::info!(
                "Invoking {} ({})",
                f.handler.clone().unwrap_or_default(),
                self.opts
                    .runtime
                    .clone()
                    .or(f.runtime.clone())
                    .unwrap_or_default()
            );
        }
        Ok(f)
    }

    /// [`Self::get_function`] without the log line.
    fn lookup(&self, identifier: &str) -> Result<Function, LocalError> {
        self.lookup_as(identifier, identifier)
    }

    fn lookup_as(&self, identifier: &str, shown: &str) -> Result<Function, LocalError> {
        let f = self.provider.get(identifier).cloned().ok_or_else(|| {
            let paths: Vec<String> = self
                .provider
                .get_all()
                .iter()
                .map(Function::full_path)
                .collect();
            let options = crate::py_repr(&Value::from(paths));
            tracing::info!("{shown} not found. Possible options in your template: {options}");
            LocalError::FunctionNotFound(format!("Unable to find a Function with name '{shown}'"))
        })?;
        if f.packagetype == ZIP {
            if f.inlinecode.is_some() {
                return Err(LocalError::User(format!(
                    "Inline code is not supported for sam local commands. Please write your code in a separate file for the function {}.",
                    f.function_id
                )));
            }
        } else if f.packagetype == IMAGE && f.imageuri.is_none() {
            return Err(LocalError::User(format!(
                "ImageUri not provided for Function: {shown} of PackageType: {}",
                f.packagetype
            )));
        }
        if let Some(rt) = self.opts.runtime.as_deref().or(f.runtime.as_deref()) {
            runtime::validate_architecture(rt, &f.architecture()?)?;
        }
        let multi_tenant = matches!(f.tenancy_config, Some(Value::Object(_)));
        match (multi_tenant, self.opts.tenant_id.is_some()) {
            (true, false) => return Err(LocalError::User("The invoked function is enabled with tenancy configuration. Add a valid tenant ID in your request and try again.".into())),
            (false, true) => return Err(LocalError::User("The invoked function is not enabled with tenancy configuration. Remove the tenant ID from your request and try again.".into())),
            _ => {}
        }
        Ok(f)
    }

    fn is_debugging(&self) -> bool {
        self.opts.debug.is_active()
    }

    /// Debug options apply to `f`: always when cold, only to `--debug-function` when warm
    /// (`WarmLambdaRuntime` filters the debug context by function name).
    fn debugging(&self, f: &Function) -> bool {
        self.is_debugging()
            && (self.opts.warm_containers.is_none()
                || self.opts.debug_function.as_deref() == Some(f.name.as_str()))
    }

    fn invoke_image_for(&self, f: &Function) -> Option<String> {
        let mut default = None;
        for spec in &self.opts.invoke_images {
            match spec.split_once('=') {
                Some((k, v)) if k == f.function_id || k == f.name || k == f.full_path() => {
                    return Some(v.to_string())
                }
                Some(_) => {}
                None => default = Some(spec.clone()),
            }
        }
        default
    }

    /// `resolve_code_path(cwd, codeuri)`.
    fn code_path(&self, codeuri: &str) -> PathBuf {
        let p = Path::new(codeuri);
        if p.is_absolute() {
            return p.to_path_buf();
        }
        let cwd = if self.cwd.as_os_str().is_empty() || self.cwd == Path::new(".") {
            std::env::current_dir().unwrap_or_default()
        } else if self.cwd.is_relative() {
            std::env::current_dir().unwrap_or_default().join(&self.cwd)
        } else {
            self.cwd.clone()
        };
        providers::normpath(&cwd.join(p))
    }

    /// `_unzip_file`: extract an archive into a temp dir kept until the runner is dropped.
    fn extract(&self, archive: &Path) -> Result<PathBuf, LocalError> {
        let dir = crate::unzip::unzip_to_temp(archive, self.opts.mount_symlinks)?;
        let real = dir.path().canonicalize()?;
        self.unzipped
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(dir);
        Ok(real)
    }

    async fn container_spec(&self, f: &Function) -> Result<(ContainerSpec, i64), LocalError> {
        let runtime_name = self.opts.runtime.clone().or_else(|| f.runtime.clone());
        let arch = f.architecture()?;
        if f.packagetype == ZIP {
            match runtime_name.as_deref() {
                Some(rt) if runtime::is_supported(rt) => {}
                other => {
                    return Err(LocalError::User(format!(
                        "Unsupported Lambda runtime: {}. For a list of supported runtimes, please visit https://docs.aws.amazon.com/lambda/latest/dg/lambda-runtimes.html",
                        other.unwrap_or("None")
                    )))
                }
            }
        }
        let shell_env = self
            .opts
            .shell_env
            .clone()
            .unwrap_or_else(|| std::env::vars().collect());
        let mut creds = self.opts.aws_creds.clone().unwrap_or_default();
        if self.opts.region.is_some() || creds.region.is_none() {
            creds.region = env_vars::session_region(
                self.opts.region.as_deref(),
                self.opts.profile.as_deref(),
                &shell_env,
            );
        }
        let mut envs = env_vars::make_env_vars(
            f,
            self.env_vars_file.as_ref(),
            shell_env,
            creds,
            self.debugging(f),
        )?;
        let timeout = self.timeout_for(f);
        let memory = f.memory.filter(|m| *m != 0).unwrap_or(DEFAULT_MEMORY_MB);
        envs.timeout = Some(timeout);
        envs.memory = Some(memory);
        let mut env = envs.resolve();

        // `LambdaRuntime.create`: `_get_code_dir` for the function's code, then
        // `_unarchived_layer` for each layer, before the image is built.
        let fn_archive = match (&f.codeuri, f.packagetype == IMAGE) {
            (Some(c), false) => {
                let p = self.code_path(c);
                if p.is_file() && crate::unzip::is_archive(&p) {
                    Some(self.extract(&p)?)
                } else {
                    None
                }
            }
            _ => None,
        };
        let mut layers = f.layers.clone();
        for l in &mut layers {
            if let Some(c) = &l.codeuri {
                let p = Path::new(c);
                if p.is_file() && crate::unzip::is_archive(p) {
                    l.codeuri = Some(self.extract(p)?.display().to_string());
                }
            }
        }
        let invoke_image = self.invoke_image_for(f);
        let layer_cache = self
            .opts
            .layer_cache_basedir
            .clone()
            .unwrap_or_else(crate::layers::default_cache_dir);
        // `LambdaImage.docker_client`: validated once, at the image builder's first use.
        static IMAGE_CLIENT: std::sync::Once = std::sync::Once::new();
        IMAGE_CLIENT.call_once(crate::engine::replay_admin_logs);
        let image = docker::ensure_image(
            &self.docker,
            &ImageRequest {
                runtime: runtime_name.as_deref(),
                packagetype: &f.packagetype,
                imageuri: f.imageuri.as_deref(),
                layers: &layers,
                architecture: &arch,
                invoke_image: invoke_image.as_deref(),
                skip_pull_image: self.opts.skip_pull_image,
                force_image_build: self.opts.force_image_build,
                rie_dir: self.opts.rie_dir.as_deref(),
                layer_cache: &layer_cache,
                layer_fetcher: self.opts.layer_fetcher.as_ref(),
                mount_symlinks: self.opts.mount_symlinks,
            },
        )
        .await?;

        let debug = self.debugging(f).then_some(&self.opts.debug);
        let (entry, debug_env) = runtime::debug_settings(runtime_name.as_deref(), debug)?;
        let mut entrypoint = entry.clone();
        let mut cmd: Vec<String> = Vec::new();
        let mut working_dir = "/var/task".to_string();
        let mut code_dir = None;
        if f.packagetype == IMAGE {
            let cfg = docker::image_config(&self.docker, &image).await;
            let ic = f.imageconfig.as_ref();
            let list = |v: Option<&Value>| -> Option<Vec<String>> {
                v.and_then(Value::as_array).map(|a| {
                    a.iter()
                        .map(|x| x.as_str().unwrap_or_default().to_string())
                        .collect()
                })
            };
            cmd = list(ic.and_then(|c| c.get("Command")))
                .or_else(|| cfg.as_ref().and_then(|c| c.cmd.clone()))
                .unwrap_or_default();
            if env
                .get("AWS_LAMBDA_FUNCTION_HANDLER")
                .is_none_or(|h| h.is_empty())
            {
                if let Some(first) = cmd.first() {
                    env.insert("AWS_LAMBDA_FUNCTION_HANDLER".into(), first.clone());
                }
            }
            let extra = list(ic.and_then(|c| c.get("EntryPoint")))
                .or_else(|| cfg.as_ref().and_then(|c| c.entrypoint.clone()));
            if let Some(extra) = extra {
                if entry == runtime::default_entrypoint() {
                    entrypoint.extend(extra);
                }
            }
            working_dir = ic
                .and_then(|c| c.get("WorkingDirectory"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| cfg.as_ref().and_then(|c| c.working_dir.clone()))
                .unwrap_or_default();
        } else if let Some(c) = &f.codeuri {
            let p = self.code_path(c);
            if !p.exists() {
                tracing::warn!(
                    "Local code path '{}' does not exist. It will be mounted as an empty directory in the container, which will likely cause the invocation to fail. Verify the CodeUri/ContentUri of your function or layer, or run 'sam build' if the path is a build artifact.",
                    p.display()
                );
            }
            code_dir = Some(fn_archive.clone().unwrap_or(p));
        }
        env.extend(debug_env);

        let mut exposed = BTreeMap::new();
        let mut extra_volumes = Vec::new();
        let (mut security_opt, mut cap_add) = (Vec::new(), Vec::new());
        if let Some(d) = debug {
            for p in &d.debug_ports {
                exposed.insert(*p, *p);
            }
            if let Some(path) = &d.debugger_path {
                extra_volumes.push(format!("{path}:{}:ro", runtime::DEBUGGER_MOUNT_PATH));
            }
            if runtime_name.as_deref() == Some("go1.x") {
                security_opt.push("seccomp:unconfined".into());
                cap_add.push("SYS_PTRACE".into());
            }
        }
        let labels = HashMap::from([
            ("sam.cli.container.type".to_string(), "lambda".to_string()),
            ("sam.cli.function.name".to_string(), f.full_path()),
            (
                "sam.cli.runtime".to_string(),
                runtime_name.clone().unwrap_or_else(|| "unknown".into()),
            ),
        ]);
        Ok((
            ContainerSpec {
                image,
                entrypoint,
                cmd,
                working_dir,
                code_dir,
                env,
                memory_mb: (!self.opts.no_memory_limit).then_some(memory),
                exposed_ports: exposed,
                extra_volumes,
                security_opt,
                cap_add,
                extra_hosts: self
                    .opts
                    .add_host
                    .iter()
                    .map(|(h, ip)| format!("{h}:{ip}"))
                    .collect(),
                dns: self.opts.container_dns.clone(),
                labels,
                network: self.opts.docker_network.clone(),
                container_host: self.opts.container_host.clone(),
                container_host_interface: self.opts.container_host_interface.clone(),
                durable_network: None,
                network_host: None,
            },
            timeout,
        ))
    }

    /// `get_or_create_emulator_container`: the emulator, started (or attached) once.
    async fn emulator(&mut self) -> Result<&mut DurableEmulator, LocalError> {
        if self.emulator.is_none() {
            let mut e = DurableEmulator::new(self.opts.skip_pull_image)?;
            e.start_or_attach().await?;
            tracing::debug!("Created and started durable functions emulator container");
            self.emulator = Some(e);
        }
        Ok(self.emulator.as_mut().expect("set above"))
    }

    /// `DurableLambdaContainer.__init__` / `create`: the container calls the emulator for
    /// its checkpoints (`AWS_ENDPOINT_URL_LAMBDA`) and, with a containerized emulator, is
    /// created on the emulator's network under a name the emulator invokes it by.
    async fn durable_spec(&mut self, spec: &mut ContainerSpec) -> Result<(), LocalError> {
        let cfg = self.emulator().await?.cfg.clone();
        let endpoint = if cfg.external {
            format!("http://host.docker.internal:{}", cfg.port)
        } else {
            cfg.network_endpoint()
        };
        spec.env.insert("AWS_ENDPOINT_URL_LAMBDA".into(), endpoint);
        spec.extra_hosts
            .retain(|h| h.split(':').next() != Some("host.docker.internal"));
        spec.extra_hosts
            .push("host.docker.internal:host-gateway".into());
        if !cfg.external {
            spec.durable_network = Some(crate::durable::emulator::NETWORK_NAME.into());
            spec.network_host = Some(crate::durable::invoke::network_host());
        }
        Ok(())
    }

    async fn start_container(
        &mut self,
        f: &Function,
    ) -> Result<(LambdaContainer, i64), LocalError> {
        let (mut spec, timeout) = self.container_spec(f).await?;
        if f.durable_config.is_some() {
            self.durable_spec(&mut spec).await?;
        }
        // ContainerManager.create / Container.create log lines.
        if self.opts.skip_pull_image {
            tracing::info!("Requested to skip pulling images ...\n");
        } else {
            tracing::info!("Using local image: {}.\n", spec.image);
        }
        if let Some(code) = spec.code_dir.clone() {
            tracing::info!(
                "Mounting {} as /var/task:ro,delegated, inside runtime container",
                code.display()
            );
            spec.extra_volumes.extend(symlink_volumes(
                &code,
                &spec.working_dir,
                self.opts.mount_symlinks,
            ));
        }
        let c = LambdaContainer::create(&self.docker, &spec).await?;
        // From here on an interrupt must remove it (see `invoke`).
        self.live.push(c.id.clone());
        let mut c = c;
        if let Err(e) = c.start(&self.docker, self.sink.clone()).await {
            let _ = self.discard(c).await;
            return Err(e);
        }
        Ok((c, timeout))
    }

    /// Stop and remove a container this runner created.
    async fn discard(&mut self, mut c: LambdaContainer) -> Result<(), LocalError> {
        let r = c.stop_and_remove(&self.docker, self.opts.shutdown).await;
        self.live.retain(|id| *id != c.id);
        r
    }

    async fn warm_container(&mut self, full_path: &str) -> Result<i64, LocalError> {
        let f = self.lookup(full_path)?;
        let path = f.full_path();
        let changed = self
            .warm_configs
            .get(&path)
            .is_some_and(|old| !same_container_config(old, &f));
        if changed {
            if let Some(c) = self.warm.remove(&path) {
                let _ = self.discard(c).await;
            }
            self.warm_configs.remove(&path);
            if let Some(w) = &self.watcher {
                w.unwatch(&path);
            }
        }
        let timeout = if self.warm.contains_key(&f.full_path()) {
            tracing::info!("Lambda function '{}' is already running", f.full_path());
            self.timeout_for(&f)
        } else {
            let (c, t) = self.start_container(&f).await?;
            self.watch_function(&f, &c.id).await;
            self.warm.insert(f.full_path(), c);
            self.warm_configs.insert(f.full_path(), f.clone());
            t
        };
        Ok(timeout)
    }

    /// `LambdaFunctionObserver.watch`: ZIP code and local layer paths, or the image.
    async fn watch_function(&self, f: &Function, container_id: &str) {
        let Some(w) = &self.watcher else {
            return;
        };
        if f.packagetype == IMAGE {
            let uri = f.imageuri.clone().unwrap_or_default();
            let id = self
                .docker
                .inspect_image(&uri)
                .await
                .ok()
                .and_then(|i| i.id);
            w.watch_image(&f.full_path(), container_id, &uri, id);
            return;
        }
        let mut paths: Vec<PathBuf> = f.codeuri.iter().map(|c| self.code_path(c)).collect();
        paths.extend(
            f.layers
                .iter()
                .filter_map(|l| l.codeuri.as_deref())
                .map(|c| self.code_path(c)),
        );
        w.watch_paths(&f.full_path(), container_id, paths);
    }

    /// Function timeout (default 3 s), or `MAX_DEBUG_TIMEOUT` while debugging.
    fn timeout_for(&self, f: &Function) -> i64 {
        if self.debugging(f) {
            MAX_DEBUG_TIMEOUT
        } else {
            f.timeout
                .filter(|t| *t != 0)
                .unwrap_or(DEFAULT_TIMEOUT_SECONDS)
        }
    }

    /// Invoke one function with `event`. Cold mode creates and removes a container per call;
    /// warm mode keeps one container per function until [`Self::shutdown`].
    ///
    /// SIGINT (Ctrl-C) or SIGTERM while this runs aborts it and removes every container the
    /// runner created (warm ones too, as upstream's `InvokeContext.__exit__`), then returns
    /// empty stdout with `interrupted` set: upstream swallows the `KeyboardInterrupt` in
    /// `LambdaRuntime.invoke` and cleans up in its `finally`.
    pub async fn invoke(
        &mut self,
        identifier: &str,
        event: &str,
    ) -> Result<InvokeOutput, LocalError> {
        self.refresh()?;
        let f = self.get_function(identifier)?;
        self.invoke_found(f, event, REQUEST_RESPONSE).await
    }

    /// [`Self::invoke`] for a function [`Self::get_function`] already returned, with the
    /// Lambda `InvocationType`. Anything but `RequestResponse`/`Event` fails with
    /// [`LocalError::UnsupportedInvocationType`] once the container is up, as upstream's
    /// `LambdaRuntime.invoke`.
    pub async fn invoke_found(
        &mut self,
        f: Function,
        event: &str,
        invocation_type: &str,
    ) -> Result<InvokeOutput, LocalError> {
        if !self.signal_abort {
            return self.invoke_function(f, event, invocation_type).await;
        }
        let sig = tokio::select! {
            r = self.invoke_function(f.clone(), event, invocation_type) => return r,
            sig = interrupted() => sig,
        };
        tracing::info!("{sig} received. Aborting Lambda execution");
        self.warm.clear();
        self.live.clear();
        // Every container of this process, including one whose create the signal interrupted.
        docker::cleanup_all().await;
        if let Some(mut e) = self.emulator.take() {
            e.stop().await;
        }
        Ok(InvokeOutput {
            interrupted: true,
            function: f.full_path(),
            ..Default::default()
        })
    }

    async fn invoke_function(
        &mut self,
        f: Function,
        event: &str,
        invocation_type: &str,
    ) -> Result<InvokeOutput, LocalError> {
        if f.durable_config.is_some() {
            return self.invoke_durable(f, event, invocation_type).await;
        }
        let path = f.full_path();
        let warm = self.opts.warm_containers.is_some();
        let (mut cold, timeout) = if warm {
            let t = self.warm_container(&path).await?;
            (None, t)
        } else {
            let (c, t) = self.start_container(&f).await?;
            (Some(c), t)
        };
        if invocation_type != EVENT && invocation_type != REQUEST_RESPONSE {
            if let Some(c) = cold.take() {
                let _ = self.discard(c).await;
            }
            return Err(LocalError::UnsupportedInvocationType(format!(
                "invocation-type: {invocation_type} is not supported. Only Event and RequestResponse are supported."
            )));
        }
        let debugging = self.debugging(&f);
        let result = {
            let c = match cold.as_ref() {
                Some(c) => c,
                None => &self.warm[&path],
            };
            let r = self
                .wait_for_result(c, &path, event, timeout, debugging)
                .await;
            // Let the invoke's REPORT line out first (upstream's log-event wait,
            // `self._logs_thread_event.wait(timeout=1)`, container.py:632, same 1 s cap):
            // the closing newline is written before any teardown.
            if matches!(r, Ok(Some(_))) {
                c.wait_for_report(Duration::from_secs(1)).await;
            }
            r
        };
        let responded = matches!(result, Ok(Some(_)));
        let mut timed_out = false;
        let out = match result {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                timed_out = true;
                if warm {
                    // Upstream's warm timer stops the container; drop it so the next invoke
                    // recreates it.
                    if let Some(c) = self.warm.remove(&path) {
                        let _ = self.discard(c).await;
                    }
                    self.warm_configs.remove(&path);
                    if let Some(w) = &self.watcher {
                        w.unwatch(&path);
                    }
                }
                Vec::new()
            }
            Err(LocalError::NoResponse) => {
                tracing::info!("No response from invoke container for {}", f.name);
                Vec::new()
            }
            Err(LocalError::ConnectionTimeout(m)) => {
                tracing::info!("{m}");
                Vec::new()
            }
            Err(e) => {
                if let Some(c) = cold.take() {
                    let _ = self.discard(c).await;
                }
                return Err(e);
            }
        };
        let newline = |sink: &LogSink| {
            if let Ok(mut w) = sink.lock() {
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            }
        };
        // A response ends `Container.wait_for_result` with this newline (container.py:640);
        // only then does `LambdaRuntime._on_invoke_done` check the exit state and remove a
        // cold container, so whatever the container prints while it is torn down (the RIE's
        // "Failed to get next invocation" under SIGKILL) comes after it.
        if responded {
            newline(&self.sink);
        }
        if let Some(c) = cold.take() {
            let oom = c.oom_killed(&self.docker).await;
            self.discard(c).await?;
            if oom {
                return Err(LocalError::OutOfMemory { stdout: out });
            }
        }
        if !responded {
            newline(&self.sink);
        }
        Ok(InvokeOutput {
            stdout: out,
            timed_out,
            function: path,
            interrupted: false,
            durable_execution_arn: None,
        })
    }

    /// `DurableLambdaContainer.wait_for_result`: start the container, start the execution on
    /// the emulator (which invokes the container), then wait for it to finish (`Event`: on a
    /// task of its own). The container is removed once the execution is done, unless warm.
    async fn invoke_durable(
        &mut self,
        f: Function,
        event: &str,
        invocation_type: &str,
    ) -> Result<InvokeOutput, LocalError> {
        let path = f.full_path();
        let warm = self.opts.warm_containers.is_some();
        let mut cold = if warm {
            self.warm_container(&path).await?;
            None
        } else {
            Some(self.start_container(&f).await?.0)
        };
        let emulator = self.emulator().await?;
        emulator.start_or_attach().await?;
        let (cfg, client) = (emulator.cfg.clone(), emulator.client.clone());
        let started = {
            let c = match cold.as_ref() {
                Some(c) => c,
                None => &self.warm[&path],
            };
            match c.wait_for_socket().await {
                Err(e) => Err(e),
                Ok(()) => {
                    tracing::debug!("Starting durable execution");
                    let endpoint = match (&c.network_host, cfg.external) {
                        (Some(h), false) => format!("http://{h}:{}", docker::RAPID_PORT_CONTAINER),
                        _ => format!("http://localhost:{}", c.host_port),
                    };
                    let config = f.durable_config.clone().unwrap_or(Value::Null);
                    crate::durable::invoke::start_durable_execution(
                        cfg.port,
                        self.opts.durable_execution_name.as_deref(),
                        event,
                        &endpoint,
                        &config,
                    )
                    .await
                }
            }
        };
        let arn = match started {
            Ok(a) => a,
            Err(e) => {
                if let Some(c) = cold.take() {
                    let _ = self.discard(c).await;
                }
                return match e {
                    LocalError::ConnectionTimeout(m) => {
                        tracing::info!("{m}");
                        Ok(InvokeOutput {
                            function: path,
                            ..Default::default()
                        })
                    }
                    e => Err(e),
                };
            }
        };
        let client = client.ok_or_else(|| {
            LocalError::User("Durable functions emulator client not initialized".into())
        })?;
        if self.cli_context {
            if let Some(a) = &arn {
                eprintln!("{}", crate::durable::format::format_execution_started(a));
            }
        }
        let arn_s = arn.clone().unwrap_or_else(|| "None".into());
        if invocation_type == EVENT {
            // The completion runs in the background; like upstream's thread (no request
            // context), it counts as the CLI for callback announcements.
            let id = cold.as_ref().map(|c| c.id.clone());
            if let Some(i) = &id {
                self.live.retain(|l| l != i);
            }
            let docker = self.docker.clone();
            let shutdown = self.opts.shutdown;
            let task = tokio::spawn(async move {
                crate::durable::invoke::wait_for_execution(&client, &arn_s, true).await;
                if let Some(mut c) = cold {
                    if let Err(e) = c.stop_and_remove(&docker, shutdown).await {
                        tracing::error!("Error stopping/deleting lambda container: {e}");
                    }
                }
            });
            self.durable_tasks.retain(|(t, _)| !t.is_finished());
            self.durable_tasks.push((task, id));
            return Ok(InvokeOutput {
                function: path,
                durable_execution_arn: arn,
                ..Default::default()
            });
        }
        let details =
            crate::durable::invoke::wait_for_execution(&client, &arn_s, self.cli_context).await;
        if let Some(c) = cold.take() {
            if let Err(e) = self.discard(c).await {
                tracing::error!("Error stopping/deleting lambda container: {e}");
            }
        }
        let mut stdout = Vec::new();
        if let Some(d) = &details {
            if self.cli_context {
                crate::durable::invoke::show_completion_commands(&arn_s, d)?;
            } else if d.get("Status").and_then(Value::as_str) == Some("SUCCEEDED") {
                // `_write_execution_result_to_stdout`: only a non-empty result.
                if let Some(r) = d.get("Result").and_then(Value::as_str) {
                    stdout = r.as_bytes().to_vec();
                }
            }
        }
        Ok(InvokeOutput {
            stdout,
            function: path,
            durable_execution_arn: arn,
            ..Default::default()
        })
    }

    /// `Container.wait_for_result` with the timeout timer of `_configure_interrupt`.
    /// `Ok(None)` means the function timed out.
    async fn wait_for_result(
        &self,
        c: &LambdaContainer,
        full_path: &str,
        event: &str,
        timeout: i64,
        debugging: bool,
    ) -> Result<Option<Vec<u8>>, LocalError> {
        c.wait_for_socket().await?;
        let call = c.invoke_http(event, self.opts.tenant_id.as_deref());
        let (body, is_image) = if debugging {
            call.await?
        } else {
            match tokio::time::timeout(Duration::from_secs(timeout.max(0) as u64), call).await {
                Ok(r) => r?,
                Err(_) => {
                    tracing::info!("Function '{full_path}' timed out after {timeout} seconds");
                    eprintln!("Function '{full_path}' timed out after {timeout} seconds");
                    return Ok(None);
                }
            }
        };
        if is_image {
            return Ok(Some(body));
        }
        Ok(Some(python_json_roundtrip(&body)))
    }

    /// Stop and remove every warm container, all at once (one stop timeout in total, not one
    /// per container).
    pub async fn shutdown(&mut self) {
        // `clean_running_containers_and_related_resources` stops the observer too.
        self.watcher = None;
        self.warm_configs.clear();
        let mut warm: Vec<LambdaContainer> = self.warm.drain().map(|(_, c)| c).collect();
        let docker = &self.docker;
        let event = self.opts.shutdown;
        futures_util::future::join_all(warm.iter_mut().map(|c| c.stop_and_remove(docker, event)))
            .await;
        self.live.retain(|id| !warm.iter().any(|c| c.id == *id));
        // `clean_runtime_containers`: durable executions still polled in the background lose
        // their container, and the emulator is stopped.
        for (task, id) in self.durable_tasks.drain(..) {
            task.abort();
            if let Some(id) = id {
                let _ = docker::remove(&self.docker, &id).await;
            }
        }
        if let Some(mut e) = self.emulator.take() {
            tracing::debug!("Stopping durable functions emulator container");
            e.stop().await;
        }
    }
}

/// `Container._create_mapped_symlink_files`: a bind mount (`host:container:ro,delegated`) for
/// each top-level symlink of `host_dir`, at its resolved path. Without `mount_symlinks` only
/// symlinks resolving to a `node_modules` directory are mounted; the others are logged.
fn symlink_volumes(host_dir: &Path, working_dir: &str, mount_symlinks: bool) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(host_dir) else {
        tracing::debug!("Host directory not found, skip resolving symlinks");
        return Vec::new();
    };
    // A dict keyed by the resolved path upstream: a second link to the same target wins.
    let mut volumes: Vec<(PathBuf, String)> = Vec::new();
    for e in entries.flatten() {
        let path = e.path();
        if !path.is_symlink() {
            continue;
        }
        // `os.path.realpath` (non-strict): a dangling link resolves as far as it can.
        let resolved = std::fs::canonicalize(&path).unwrap_or_else(|_| {
            std::fs::read_link(&path)
                .map(|t| providers::normpath(&host_dir.join(t)))
                .unwrap_or_else(|_| path.clone())
        });
        let node_modules = resolved.file_name().is_some_and(|n| n == "node_modules");
        if !node_modules && !mount_symlinks {
            tracing::info!(
                "Not mounting symlink ({} -> {}) by default. Use --mount-symlinks to always mount symlinks in the container",
                path.display(),
                resolved.display()
            );
            continue;
        }
        let target = format!(
            "{}/{}",
            working_dir.trim_end_matches('/'),
            e.file_name().to_string_lossy()
        );
        tracing::info!(
            "Mounting resolved symlink ({} -> {}) as {target}:ro,delegated, inside runtime container",
            path.display(),
            resolved.display()
        );
        volumes.retain(|(r, _)| *r != resolved);
        volumes.push((resolved, target));
    }
    volumes
        .into_iter()
        .map(|(r, t)| format!("{}:{t}:ro,delegated", r.display()))
        .collect()
}

/// Resolves on the next SIGINT/SIGTERM (Ctrl-C elsewhere) and names it; never if no handler
/// installs. Servers (`start-lambda`) await it for their own shutdown and turn the
/// per-invoke abort off ([`LocalLambdaRunner::set_signal_abort`]).
///
/// shortcut: for `local invoke`, a signal that arrives while no invoke is running is not
/// seen once tokio's handler is installed.
pub async fn interrupted() -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match (
            signal(SignalKind::interrupt()),
            signal(SignalKind::terminate()),
        ) {
            (Ok(mut int), Ok(mut term)) => tokio::select! {
                _ = int.recv() => "SIGINT",
                _ = term.recv() => "SIGTERM",
            },
            _ => std::future::pending().await,
        }
    }
    #[cfg(not(unix))]
    {
        match tokio::signal::ctrl_c().await {
            Ok(()) => "Ctrl+C",
            Err(_) => std::future::pending().await,
        }
    }
}

/// `json.dumps(json.loads(body), ensure_ascii=False)`, or the body unchanged when it is not
/// JSON. Integers keep every digit, as Python's do.
pub fn python_json_roundtrip(body: &[u8]) -> Vec<u8> {
    crate::pyjson_redump::redump(body).map_or_else(|| body.to_vec(), String::into_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symlinks_are_mounted_like_upstream() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("deps/node_modules")).unwrap();
        std::fs::create_dir_all(root.join("shared")).unwrap();
        let code = root.join("code");
        std::fs::create_dir_all(&code).unwrap();
        std::os::unix::fs::symlink(root.join("deps/node_modules"), code.join("node_modules"))
            .unwrap();
        std::os::unix::fs::symlink(root.join("shared"), code.join("lib")).unwrap();
        let real = |p: &str| std::fs::canonicalize(root.join(p)).unwrap();
        let nm = format!(
            "{}:/var/task/node_modules:ro,delegated",
            real("deps/node_modules").display()
        );
        let lib = format!("{}:/var/task/lib:ro,delegated", real("shared").display());
        assert_eq!(symlink_volumes(&code, "/var/task", false), vec![nm.clone()]);
        let mut all = symlink_volumes(&code, "/var/task", true);
        all.sort();
        let mut want = vec![lib, nm];
        want.sort();
        assert_eq!(all, want);
        assert!(symlink_volumes(&root.join("missing"), "/var/task", true).is_empty());
    }

    #[test]
    fn durable_config_marks_durable_functions() {
        let stack = sam_providers::Stack {
            parent_stack_path: String::new(),
            name: String::new(),
            location: "template.yaml".into(),
            parameters: Map::new(),
            template: serde_json::json!({"Resources": {
                "Plain": {"Type": "AWS::Serverless::Function",
                          "Properties": {"Handler": "a.h", "Runtime": "python3.13", "CodeUri": "."}},
                "Durable": {"Type": "AWS::Lambda::Function",
                            "Properties": {"Handler": "a.h", "Runtime": "python3.13", "Code": ".",
                                           "DurableConfig": {"ExecutionTimeout": 60}}}
            }}),
            metadata: Map::new(),
            original_template: None,
        };
        let p = FunctionProvider::new(vec![stack]).unwrap();
        let durable: Vec<&str> = p
            .get_all()
            .iter()
            .filter(|f| f.durable_config.is_some())
            .map(|f| f.name.as_str())
            .collect();
        assert_eq!(durable, ["Durable"]);
    }

    #[test]
    fn response_is_reserialized_like_python() {
        let got = python_json_roundtrip(
            r#"{"statusCode":200,"body":"{\"message\": \"hello world\"}","x":[1,2.50,"é"]}"#
                .as_bytes(),
        );
        assert_eq!(
            String::from_utf8(got).unwrap(),
            r#"{"statusCode": 200, "body": "{\"message\": \"hello world\"}", "x": [1, 2.5, "é"]}"#
        );
        assert_eq!(python_json_roundtrip(b"not json"), b"not json");
        assert_eq!(python_json_roundtrip(b"null"), b"null");
    }

    /// F3: Python ints are unbounded; the expected text is CPython 3's
    /// `json.dumps(json.loads(body), ensure_ascii=False)` of the same bytes.
    #[test]
    fn big_ints_and_python_loads_quirks_round_trip_exactly() {
        let body = "\u{feff} {\"n\": 12345678901234567890123, \"m\": -0, \"f\": 1E2, \"z\": -0.0, \"e\":1e400, \"d\": {\"a\":1,\"b\":[],\"a\":2}, \"s\":\"\\u00e9\\ud83d\\ude00\\n\\u0001/\", \"o\":{}, \"x\":NaN}";
        assert_eq!(
            String::from_utf8(python_json_roundtrip(body.as_bytes())).unwrap(),
            "{\"n\": 12345678901234567890123, \"m\": 0, \"f\": 100.0, \"z\": -0.0, \"e\": Infinity, \"d\": {\"a\": 2, \"b\": []}, \"s\": \"é😀\\n\\u0001/\", \"o\": {}, \"x\": NaN}"
        );
        assert_eq!(
            python_json_roundtrip(b"[-10000000000000000000000, 18446744073709551616]"),
            b"[-10000000000000000000000, 18446744073709551616]"
        );
        // Rejected by Python's json.loads (or, for the lone surrogate, not representable):
        // returned as is.
        for raw in [
            &b"01"[..],
            b"[1,]",
            b"{\"a\" 1}",
            b"\"\\ud800\"",
            b"\"a\x01\"",
            b"1 2",
        ] {
            assert_eq!(
                python_json_roundtrip(raw),
                raw,
                "{:?}",
                String::from_utf8_lossy(raw)
            );
        }
    }
}
