//! `DurableFunctionsEmulatorContainer` (`samcli/local/docker/durable_functions_emulator_container.py`)
//! and `DurableContext` (`samcli/commands/local/cli_common/durable_context.py`): find or start
//! the emulator container, or use an external emulator
//! (`DURABLE_EXECUTIONS_EXTERNAL_EMULATOR_PORT`), and hand out a [`DurableFunctionsClient`].
//!
//! The emulator port is published on 127.0.0.1 only and the container joins
//! [`NETWORK_NAME`], as upstream. sam-rs deviation: [`port_bindings`] refuses any
//! non-loopback host interface instead of trusting a constant.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bollard::models::{
    ContainerCreateBody, ContainerInspectResponse, HostConfig, NetworkCreateRequest, PortBinding,
};
use bollard::query_parameters::{
    CreateImageOptions, InspectContainerOptions, InspectNetworkOptions, LogsOptions,
    RemoveContainerOptions, StopContainerOptions,
};
use bollard::Docker;
use futures_util::StreamExt;

use super::client::DurableFunctionsClient;
use crate::LocalError;

pub const EMULATOR_IMAGE_PREFIX: &str =
    "public.ecr.aws/durable-functions/aws-durable-execution-emulator";
pub const CONTAINER_NAME: &str = "sam-durable-execution-emulator";
pub const EMULATOR_DATA_DIR_NAME: &str = ".durable-executions-local";
pub const EMULATOR_PORT: u16 = 9014;
/// The network the emulator and durable Lambda containers share.
pub const NETWORK_NAME: &str = "sam-durable-execution";
/// The only host interface the emulator port is published on.
pub const HOST_INTERFACE: &str = "127.0.0.1";
const CONTAINER_DATA_DIR: &str = "/tmp/.durable-executions-local";

pub const ENV_EXTERNAL_EMULATOR_PORT: &str = "DURABLE_EXECUTIONS_EXTERNAL_EMULATOR_PORT";
pub const ENV_STORE_TYPE: &str = "DURABLE_EXECUTIONS_STORE_TYPE";
pub const ENV_TIME_SCALE: &str = "DURABLE_EXECUTIONS_TIME_SCALE";
pub const ENV_CAPTURE_LOGS: &str = "DURABLE_EXECUTIONS_CAPTURE_LOGS";
pub const ENV_CONTAINER_NAME: &str = "DURABLE_EXECUTIONS_CONTAINER_NAME";
pub const ENV_EMULATOR_PORT: &str = "DURABLE_EXECUTIONS_EMULATOR_PORT";
pub const ENV_EMULATOR_IMAGE_TAG: &str = "DURABLE_EXECUTIONS_EMULATOR_IMAGE_TAG";

/// What the environment configures (read once, as upstream's `__init__`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmulatorConfig {
    /// `DURABLE_EXECUTIONS_EXTERNAL_EMULATOR_PORT` is set: no container.
    pub external: bool,
    pub port: u16,
    /// `None` in external mode.
    pub container_name: Option<String>,
    pub image_tag: String,
    pub store_type: String,
    pub time_scale: String,
    pub capture_logs: bool,
}

/// Python `int(s)` for a port string (whitespace, `+`, digit-group underscores).
fn py_int(s: &str) -> Option<i64> {
    let t = s.trim();
    let digits = t.strip_prefix(['+', '-']).unwrap_or(t);
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
        || !digits.chars().all(|c| c.is_ascii_digit() || c == '_')
    {
        return None;
    }
    t.replace('_', "").parse().ok()
}

impl EmulatorConfig {
    /// `_get_emulator_port` and friends over an environment lookup.
    pub fn from_env(env: impl Fn(&str) -> Option<String>) -> Result<Self, LocalError> {
        let set = |k: &str| env(k).filter(|v| !v.is_empty());
        let external = set(ENV_EXTERNAL_EMULATOR_PORT);
        let port = match external.clone().or_else(|| set(ENV_EMULATOR_PORT)) {
            None => EMULATOR_PORT,
            Some(s) => {
                let var = if external.is_some() {
                    ENV_EXTERNAL_EMULATOR_PORT
                } else {
                    ENV_EMULATOR_PORT
                };
                // shortcut: Python accepts any int here; a value outside 0..=65535 fails later
                // there (connect/publish). sam-rs reports it as invalid at once.
                py_int(&s)
                    .and_then(|n| u16::try_from(n).ok())
                    .ok_or_else(|| LocalError::User(format!("Invalid port number in {var}: {s}")))?
            }
        };
        let external = external.is_some();
        Ok(EmulatorConfig {
            external,
            port,
            container_name: (!external)
                .then(|| env(ENV_CONTAINER_NAME).unwrap_or_else(|| CONTAINER_NAME.into())),
            image_tag: env(ENV_EMULATOR_IMAGE_TAG).unwrap_or_else(|| "latest".into()),
            store_type: env(ENV_STORE_TYPE).unwrap_or_else(|| "sqlite".into()),
            time_scale: env(ENV_TIME_SCALE).unwrap_or_else(|| "1".into()),
            capture_logs: set(ENV_CAPTURE_LOGS).is_some(),
        })
    }

    pub fn from_process_env() -> Result<Self, LocalError> {
        Self::from_env(|k| std::env::var(k).ok())
    }

    pub fn image(&self) -> String {
        format!("{EMULATOR_IMAGE_PREFIX}:{}", self.image_tag)
    }

    /// `network_endpoint`: how containers on [`NETWORK_NAME`] reach the emulator.
    pub fn network_endpoint(&self) -> String {
        format!(
            "http://{}:{}",
            self.container_name.as_deref().unwrap_or("None"),
            self.port
        )
    }
}

/// The port map for publishing `port/tcp` on `interface`; refuses a non-loopback interface.
pub fn port_bindings(
    interface: &str,
    port: u16,
) -> Result<HashMap<String, Option<Vec<PortBinding>>>, LocalError> {
    match interface.parse::<std::net::IpAddr>() {
        Ok(ip) if ip.is_loopback() => {}
        _ => {
            return Err(LocalError::User(format!(
                "Refusing to publish the durable functions emulator port on {interface}: sam-rs only publishes container ports on loopback"
            )))
        }
    }
    Ok(HashMap::from([(
        format!("{port}/tcp"),
        Some(vec![PortBinding {
            host_ip: Some(interface.to_owned()),
            host_port: Some(port.to_string()),
        }]),
    )]))
}

/// The container `start()` creates, for `data_dir` (the host `.durable-executions-local`).
pub fn container_body(
    cfg: &EmulatorConfig,
    data_dir: &Path,
) -> Result<ContainerCreateBody, LocalError> {
    let port = cfg.port.to_string();
    let cmd = [
        "dex-local-runner",
        "start-server",
        "--host",
        "0.0.0.0",
        "--port",
        &port,
        "--log-level",
        "DEBUG",
        "--lambda-endpoint",
        "http://host.docker.internal:3001",
        "--store-type",
        &cfg.store_type,
        "--store-path",
        "/tmp/.durable-executions-local/durable-executions.db",
    ];
    let host_config = HostConfig {
        binds: Some(vec![format!(
            "{}:{CONTAINER_DATA_DIR}:rw",
            data_dir.to_string_lossy()
        )]),
        port_bindings: Some(port_bindings(HOST_INTERFACE, cfg.port)?),
        network_mode: Some(NETWORK_NAME.into()),
        extra_hosts: Some(vec!["host.docker.internal:host-gateway".into()]),
        ..Default::default()
    };
    Ok(ContainerCreateBody {
        image: Some(cfg.image()),
        cmd: Some(cmd.iter().map(|s| (*s).to_owned()).collect()),
        env: Some(vec![format!(
            "DURABLE_EXECUTION_TIME_SCALE={}",
            cfg.time_scale
        )]),
        working_dir: Some(CONTAINER_DATA_DIR.into()),
        exposed_ports: Some(HashMap::from([(
            format!("{}/tcp", cfg.port),
            HashMap::new(),
        )])),
        host_config: Some(host_config),
        ..Default::default()
    })
}

/// `_is_reusable`: on [`NETWORK_NAME`], with published ports all on [`HOST_INTERFACE`].
pub fn is_reusable(c: &ContainerInspectResponse) -> bool {
    let ns = c.network_settings.as_ref();
    let on_network = ns
        .and_then(|n| n.networks.as_ref())
        .is_some_and(|n| n.contains_key(NETWORK_NAME));
    let maps = [
        ns.and_then(|n| n.ports.as_ref()),
        c.host_config
            .as_ref()
            .and_then(|h| h.port_bindings.as_ref()),
    ];
    let ips: Vec<Option<&str>> = maps
        .into_iter()
        .flatten()
        .flat_map(|m| m.values())
        .flatten()
        .flatten()
        .map(|b| b.host_ip.as_deref())
        .collect();
    on_network && !ips.is_empty() && ips.iter().all(|ip| *ip == Some(HOST_INTERFACE))
}

fn running(c: &ContainerInspectResponse) -> bool {
    c.state
        .as_ref()
        .and_then(|s| s.status)
        .is_some_and(|s| s == bollard::models::ContainerStateStatusEnum::RUNNING)
}

fn docker_err(e: bollard::errors::Error) -> LocalError {
    LocalError::Docker(e.to_string())
}

fn is_not_found(e: &bollard::errors::Error) -> bool {
    matches!(
        e,
        bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            ..
        }
    )
}

/// The emulator: a container sam-rs started or attached to, or an external one.
pub struct DurableEmulator {
    pub cfg: EmulatorConfig,
    docker: Option<Docker>,
    container: Option<String>,
    pub client: Option<DurableFunctionsClient>,
    skip_pull_image: bool,
    /// The working directory `.durable-executions-local` lives in.
    cwd: PathBuf,
}

impl DurableEmulator {
    pub fn new(skip_pull_image: bool) -> Result<Self, LocalError> {
        let cfg = EmulatorConfig::from_process_env()?;
        if cfg.external {
            tracing::info!(
                "Using external durable functions emulator: localhost:{}",
                cfg.port
            );
        } else {
            tracing::debug!("Emulator port: {}", cfg.port);
        }
        Ok(DurableEmulator {
            cfg,
            docker: None,
            container: None,
            client: None,
            skip_pull_image,
            cwd: std::env::current_dir()?,
        })
    }

    fn docker(&mut self) -> Result<Docker, LocalError> {
        if self.docker.is_none() {
            self.docker = Some(crate::docker::connect()?);
        }
        Ok(self.docker.clone().expect("set above"))
    }

    fn name(&self) -> String {
        self.cfg.container_name.clone().unwrap_or_default()
    }

    fn make_client(&mut self) -> Result<(), LocalError> {
        self.client = Some(DurableFunctionsClient::create("localhost", self.cfg.port)?);
        Ok(())
    }

    /// `start_or_attach`: `true` when an existing emulator (or the external one) is used.
    pub async fn start_or_attach(&mut self) -> Result<bool, LocalError> {
        if self.cfg.external {
            self.make_client()?;
            return Ok(true);
        }
        let name = self.name();
        tracing::debug!("Looking for existing container: {name}");
        if let Ok(docker) = self.docker() {
            if let Ok(c) = docker
                .inspect_container(&name, None::<InspectContainerOptions>)
                .await
            {
                if running(&c) && is_reusable(&c) {
                    tracing::debug!("Reusing existing running emulator container");
                    self.container = Some(name);
                    self.make_client()?;
                    return Ok(true);
                }
                if running(&c) {
                    tracing::info!(
                        "Replacing durable functions emulator container started with an outdated configuration"
                    );
                }
                let stop = docker
                    .stop_container(&name, None::<StopContainerOptions>)
                    .await;
                let removed = match stop {
                    Ok(()) => {
                        docker
                            .remove_container(&name, None::<RemoveContainerOptions>)
                            .await
                    }
                    Err(e) => Err(e),
                };
                if let Err(e) = removed {
                    tracing::warn!("Could not remove existing container: {e}");
                }
            } else {
                tracing::debug!("No existing container found, creating new one");
            }
        }
        self.start().await?;
        Ok(false)
    }

    async fn pull_image_if_needed(&mut self, docker: &Docker) -> Result<(), LocalError> {
        let image = self.cfg.image();
        let exists = docker.inspect_image(&image).await.is_ok();
        // shortcut: upstream also re-pulls when the local image digest differs from the
        // registry's (`is_image_current`); sam-rs keeps an existing local image.
        if exists {
            tracing::debug!("Emulator image {image} exists locally");
            return Ok(());
        }
        tracing::debug!("Pulling emulator image {image}...");
        let (repo, tag) = image.rsplit_once(':').unwrap_or((image.as_str(), "latest"));
        let opts = CreateImageOptions {
            from_image: Some(repo.to_owned()),
            tag: Some(tag.to_owned()),
            ..Default::default()
        };
        let mut stream = docker.create_image(Some(opts), None, None);
        while let Some(item) = stream.next().await {
            if let Err(e) = item {
                return Err(LocalError::User(format!(
                    "Failed to pull emulator image {image}: {e}"
                )));
            }
        }
        let _ = self.skip_pull_image;
        tracing::info!("Successfully pulled image {image}");
        Ok(())
    }

    /// `get_or_create_network`.
    async fn get_or_create_network(docker: &Docker) -> Result<(), LocalError> {
        if docker
            .inspect_network(NETWORK_NAME, None::<InspectNetworkOptions>)
            .await
            .is_ok()
        {
            return Ok(());
        }
        let req = NetworkCreateRequest {
            name: NETWORK_NAME.into(),
            driver: Some("bridge".into()),
            ..Default::default()
        };
        if let Err(create_error) = docker.create_network(req).await {
            // Another process may have created it after the lookup. The re-inspect also
            // covers finch-daemon, whose create reply omits `Warning`, which bollard's
            // `NetworkCreateResponse` requires: the network exists, bollard reports a JSON
            // error, and the inspect finds it (the reply's id is never used).
            if docker
                .inspect_network(NETWORK_NAME, None::<InspectNetworkOptions>)
                .await
                .is_err()
            {
                return Err(LocalError::User(format!(
                    "Failed to create the {NETWORK_NAME} network for durable functions: {create_error}"
                )));
            }
        }
        Ok(())
    }

    /// `start`.
    pub async fn start(&mut self) -> Result<(), LocalError> {
        if self.cfg.external {
            tracing::info!("Using external durable functions emulator, skipping container start");
            return Ok(());
        }
        let data_dir = self.cwd.join(EMULATOR_DATA_DIR_NAME);
        std::fs::create_dir_all(&data_dir)?;
        let docker = self.docker()?;
        self.pull_image_if_needed(&docker).await?;
        Self::get_or_create_network(&docker).await?;
        let name = self.name();
        tracing::debug!(
            "Creating container with name={name}, port={}",
            self.cfg.port
        );
        let body = container_body(&self.cfg, &data_dir)?;
        let created = crate::engine::create_container(Some(&name), body)
            .await
            .map_err(docker_err)?;
        self.container = Some(created.id.clone());
        docker
            .start_container(
                &created.id,
                None::<bollard::query_parameters::StartContainerOptions>,
            )
            .await
            .map_err(docker_err)?;
        self.wait_for_ready(&docker, Duration::from_secs(30))
            .await?;
        self.make_client()?;
        tracing::debug!(
            "Durable Functions Emulator container started: {}",
            &created.id[..created.id.len().min(12)]
        );
        Ok(())
    }

    async fn logs(&self, docker: &Docker) -> String {
        let Some(id) = &self.container else {
            return String::new();
        };
        let opts = LogsOptions {
            stdout: true,
            stderr: true,
            ..Default::default()
        };
        let mut out = String::new();
        let mut s = docker.logs(id, Some(opts));
        while let Some(Ok(chunk)) = s.next().await {
            out.push_str(&String::from_utf8_lossy(&chunk.into_bytes()));
        }
        out
    }

    /// `_wait_for_ready`: running, and `GET /health` on the loopback port answers 200.
    async fn wait_for_ready(&self, docker: &Docker, timeout: Duration) -> Result<(), LocalError> {
        let id = self.container.clone().unwrap_or_default();
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(1))
            .build()
            .map_err(|e| LocalError::Docker(e.to_string()))?;
        let url = format!("http://localhost:{}/health", self.cfg.port);
        let start = Instant::now();
        while start.elapsed() < timeout {
            match docker
                .inspect_container(&id, None::<InspectContainerOptions>)
                .await
            {
                Ok(c) if !running(&c) => {
                    let status = c
                        .state
                        .and_then(|s| s.status)
                        .map(|s| s.to_string())
                        .unwrap_or_default();
                    tracing::error!(
                        "Durable Functions Emulator container encounters error during health check: Durable Functions Emulator container exited with status: {status}"
                    );
                    break;
                }
                Ok(_) => {
                    if let Ok(r) = http.get(&url).send().await {
                        if r.status() == reqwest::StatusCode::OK {
                            return Ok(());
                        }
                    }
                }
                Err(e) => {
                    tracing::error!(
                        "Durable Functions Emulator container encounters error during health check: {e}"
                    );
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let logs = self.logs(docker).await;
        tracing::error!("Container logs: {logs}");
        Err(LocalError::User(format!(
            "Durable Functions Emulator container failed to become ready within {} seconds. You may set the DURABLE_EXECUTIONS_EMULATOR_IMAGE_TAG env variable to a specific image to ensure that you are using a compatible version. Check https://${}. and https://github.com/aws/aws-durable-execution-sdk-python-testing/releases for valid image tags. If the problems persist, you can try updating the SAM CLI version  in case of incompatibility. You may check the emulator_data_dir for the durable-execution-emulator-{{timestamp}}.log file which contains the emulator logs. This may be useful for debugging.",
            timeout.as_secs(),
            self.cfg.image().replace("public.ecr", "gallery.ecr")
        )))
    }

    /// `stop`: stop and remove the container (logs captured first when asked).
    pub async fn stop(&mut self) {
        if self.cfg.external {
            return;
        }
        let Some(id) = self.container.take() else {
            return;
        };
        let Ok(docker) = self.docker() else {
            return;
        };
        if self.cfg.capture_logs {
            self.container = Some(id.clone());
            let logs = self.logs(&docker).await;
            self.container = None;
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let stamp = super::pytime::format(secs * 1_000_000, None)
                .replace(' ', "T")
                .replace(':', "-");
            let file = self
                .cwd
                .join(EMULATOR_DATA_DIR_NAME)
                .join(format!("durable-execution-emulator-{stamp}.log"));
            match std::fs::write(&file, logs) {
                Ok(()) => tracing::info!("Emulator logs saved to {}", file.display()),
                Err(e) => tracing::warn!("Failed to capture emulator logs: {e}"),
            }
        }
        let r = match docker
            .stop_container(&id, None::<StopContainerOptions>)
            .await
        {
            Ok(()) => {
                docker
                    .remove_container(&id, None::<RemoveContainerOptions>)
                    .await
            }
            Err(e) => Err(e),
        };
        match r {
            Ok(()) => tracing::debug!("Durable Functions Emulator container stopped and removed"),
            Err(e) if is_not_found(&e) => {
                tracing::debug!("Container already removed, skipping cleanup")
            }
            Err(e) => tracing::error!("Error stopping Durable Functions Emulator container: {e}"),
        }
    }
}

/// `DurableContext`: start or attach, run `f` with the client, then stop the container only
/// if this call started it.
pub async fn with_durable_context<T, F, Fut>(f: F) -> Result<T, LocalError>
where
    F: FnOnce(DurableFunctionsClient) -> Fut,
    Fut: std::future::Future<Output = Result<T, LocalError>>,
{
    let mut emu = DurableEmulator::new(false)?;
    let reused = emu.start_or_attach().await?;
    let client = emu.client.clone().ok_or_else(|| {
        LocalError::User("DurableContext not initialized - use within 'with' statement".into())
    })?;
    let out = f(client).await;
    if reused {
        tracing::debug!("Leaving existing durable functions emulator container running");
    } else {
        tracing::debug!("Stopping durable functions emulator container");
        emu.stop().await;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    #[test]
    fn defaults() {
        let c = EmulatorConfig::from_env(env(&[])).unwrap();
        assert!(!c.external);
        assert_eq!(c.port, 9014);
        assert_eq!(c.container_name.as_deref(), Some(CONTAINER_NAME));
        assert_eq!(
            c.image(),
            "public.ecr.aws/durable-functions/aws-durable-execution-emulator:latest"
        );
        assert_eq!(
            c.network_endpoint(),
            "http://sam-durable-execution-emulator:9014"
        );
    }

    #[test]
    fn external_port_wins_and_skips_the_container() {
        let c = EmulatorConfig::from_env(env(&[
            (ENV_EXTERNAL_EMULATOR_PORT, "5000"),
            (ENV_EMULATOR_PORT, "6000"),
            (ENV_CONTAINER_NAME, "x"),
        ]))
        .unwrap();
        assert!(c.external);
        assert_eq!(c.port, 5000);
        assert_eq!(c.container_name, None);
        // Empty means unset (Python truthiness).
        let c = EmulatorConfig::from_env(env(&[
            (ENV_EXTERNAL_EMULATOR_PORT, ""),
            (ENV_EMULATOR_PORT, " +6_001 "),
            (ENV_CONTAINER_NAME, "mine"),
            (ENV_EMULATOR_IMAGE_TAG, "v1.2"),
        ]))
        .unwrap();
        assert!(!c.external);
        assert_eq!(c.port, 6001);
        assert_eq!(c.container_name.as_deref(), Some("mine"));
        assert!(c.image().ends_with(":v1.2"));
    }

    #[test]
    fn invalid_ports_name_the_variable() {
        let e = EmulatorConfig::from_env(env(&[(ENV_EXTERNAL_EMULATOR_PORT, "abc")])).unwrap_err();
        assert_eq!(
            e.to_string(),
            "Invalid port number in DURABLE_EXECUTIONS_EXTERNAL_EMULATOR_PORT: abc"
        );
        let e = EmulatorConfig::from_env(env(&[(ENV_EMULATOR_PORT, "1__2")])).unwrap_err();
        assert_eq!(
            e.to_string(),
            "Invalid port number in DURABLE_EXECUTIONS_EMULATOR_PORT: 1__2"
        );
        assert!(EmulatorConfig::from_env(env(&[(ENV_EMULATOR_PORT, "70000")])).is_err());
    }

    #[test]
    fn publishes_on_loopback_only() {
        let c = EmulatorConfig::from_env(env(&[(ENV_EMULATOR_PORT, "9100")])).unwrap();
        let body = container_body(&c, Path::new("/w/.durable-executions-local")).unwrap();
        let hc = body.host_config.unwrap();
        let b = &hc.port_bindings.unwrap()["9100/tcp"].clone().unwrap()[0];
        assert_eq!(b.host_ip.as_deref(), Some("127.0.0.1"));
        assert_eq!(b.host_port.as_deref(), Some("9100"));
        assert_eq!(hc.network_mode.as_deref(), Some(NETWORK_NAME));
        assert_eq!(
            hc.binds.unwrap(),
            ["/w/.durable-executions-local:/tmp/.durable-executions-local:rw"]
        );
        let cmd = body.cmd.unwrap();
        assert_eq!(&cmd[4..6], ["--port", "9100"]);
        assert_eq!(body.env.unwrap(), ["DURABLE_EXECUTION_TIME_SCALE=1"]);
        for bad in ["0.0.0.0", "::", "192.168.1.2", "localhost"] {
            assert!(port_bindings(bad, 1).is_err(), "{bad}");
        }
        assert!(port_bindings("::1", 1).is_ok());
    }

    #[test]
    fn reusable_only_on_the_network_and_loopback() {
        use bollard::models::{EndpointSettings, NetworkSettings};
        let mk = |net: bool, ip: &str| ContainerInspectResponse {
            network_settings: Some(NetworkSettings {
                networks: net.then(|| {
                    HashMap::from([(NETWORK_NAME.to_owned(), EndpointSettings::default())])
                }),
                ports: Some(
                    port_bindings("127.0.0.1", 9014)
                        .unwrap()
                        .into_iter()
                        .map(|(k, v)| {
                            (
                                k,
                                v.map(|bs| {
                                    bs.into_iter()
                                        .map(|b| PortBinding {
                                            host_ip: Some(ip.into()),
                                            ..b
                                        })
                                        .collect()
                                }),
                            )
                        })
                        .collect(),
                ),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(is_reusable(&mk(true, "127.0.0.1")));
        assert!(!is_reusable(&mk(false, "127.0.0.1")));
        assert!(!is_reusable(&mk(true, "0.0.0.0")));
        assert!(!is_reusable(&ContainerInspectResponse::default()));
    }
}
