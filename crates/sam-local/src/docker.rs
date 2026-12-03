//! Docker side of `sam local`: the RIE overlay ("rapid") image, Lambda containers and the RIE
//! invoke call, over `bollard`.
//!
//! Ports `samcli/local/docker/{lambda_image.py, container.py, lambda_container.py}`.
//! Ports are always published on a loopback interface (see [`check_loopback`]).

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bollard::models::{ContainerCreateBody, HostConfig, PortBinding};
use bollard::query_parameters::{
    AttachContainerOptions, BuildImageOptions, RemoveContainerOptions, StopContainerOptions,
};
use bollard::Docker;
use futures_util::StreamExt;
use sha2::{Digest, Sha256};

use crate::runtime;
use crate::LocalError;
use sam_providers::LayerVersion;

/// Refuse `--docker-network` values that leave the loopback-only publishing: `host` (the
/// emulator on every host interface) and `container:<id>` (another container's network
/// namespace and its published ports, review L4).
pub fn check_network(network: Option<&str>) -> Result<(), LocalError> {
    match network {
        Some("host") => Err(LocalError::User(
            "--docker-network host is not supported by sam-rs: it would expose the emulator on every host interface".into(),
        )),
        Some(n) if n.starts_with("container:") => Err(LocalError::User(format!(
            "--docker-network {n} is not supported by sam-rs: joining another container's network namespace can expose the emulator through that container's published ports"
        ))),
        _ => Ok(()),
    }
}

/// Container port RIE listens on.
pub const RAPID_PORT_CONTAINER: u16 = 8080;
const LAMBDA_WORKING_DIR: &str = "/var/task";

/// SHA-256 of upstream's prebuilt RIE binaries (`samcli/local/rapid/`, aws-sam-cli 1.174.1,
/// `third_party/UPSTREAM.lock`). The binaries are used unchanged (ARCHITECTURE.md §8 #8).
pub const RIE_SHA256: &[(&str, &str)] = &[
    (
        "x86_64",
        "5ccd1df155e92aa3eb055e60fba492afdebf424626a7983b13a39aa5c2b71616",
    ),
    (
        "arm64",
        "65ade4687c22c308ff7acac6974d088d8aafaadea59e61985a083bad86f921d2",
    ),
];

/// `get_rapid_name`.
pub fn rapid_name(architecture: &str) -> String {
    format!("aws-lambda-rie-{architecture}")
}

/// Whether this build embeds the RIE binaries (cargo feature `bundled-rie`, on by default).
pub const BUNDLED_RIE: bool = cfg!(feature = "bundled-rie");

/// The RIE binaries, `third_party/aws-lambda-rie` (copied unchanged from aws-sam-cli 1.174.1);
/// a unit test asserts they hash to [`RIE_SHA256`].
#[cfg(feature = "bundled-rie")]
const EMBEDDED_RIE: &[(&str, &[u8])] = &[
    (
        "x86_64",
        include_bytes!("../../../third_party/aws-lambda-rie/aws-lambda-rie-x86_64"),
    ),
    (
        "arm64",
        include_bytes!("../../../third_party/aws-lambda-rie/aws-lambda-rie-arm64"),
    ),
];

fn embedded_rie(architecture: &str) -> Option<&'static [u8]> {
    #[cfg(feature = "bundled-rie")]
    {
        EMBEDDED_RIE
            .iter()
            .find(|(a, _)| *a == architecture)
            .map(|(_, b)| *b)
    }
    #[cfg(not(feature = "bundled-rie"))]
    {
        let _ = architecture;
        None
    }
}

/// Find and verify the RIE binary for `architecture`, and return its bytes.
///
/// Lookup: `dir` (the caller's option), then `$SAM_RS_RIE_DIR`; a file found there must match
/// the pinned SHA-256. Otherwise, with the `bundled-rie` feature, the embedded copy. The bytes
/// returned are the ones that were hashed: the image build context is written from them, never
/// from the path again, so nothing can swap the file between the check and the build.
pub fn find_rie(dir: Option<&Path>, architecture: &str) -> Result<Cow<'static, [u8]>, LocalError> {
    let env_dir = std::env::var_os("SAM_RS_RIE_DIR").map(PathBuf::from);
    find_rie_in(dir, env_dir.as_deref(), architecture)
}

fn find_rie_in(
    dir: Option<&Path>,
    env_dir: Option<&Path>,
    architecture: &str,
) -> Result<Cow<'static, [u8]>, LocalError> {
    let name = rapid_name(architecture);
    let candidates: Vec<PathBuf> = dir
        .into_iter()
        .chain(env_dir)
        .map(|d| d.join(&name))
        .collect();
    let expected = RIE_SHA256
        .iter()
        .find(|(a, _)| *a == architecture)
        .map(|(_, h)| *h)
        .ok_or_else(|| LocalError::User(format!("Unsupported architecture {architecture}")))?;
    for c in &candidates {
        if c.is_file() {
            let bytes = std::fs::read(c).map_err(|e| {
                LocalError::User(format!(
                    "Cannot read the Lambda RIE binary {}: {e}. Check SAM_RS_RIE_DIR, or unset it to use the bundled copy",
                    c.display()
                ))
            })?;
            let got = hex_sha256(&bytes);
            if got != expected {
                return Err(LocalError::User(format!(
                    "RIE binary {} has sha256 {got}, expected {expected} (upstream aws-sam-cli 1.174.1)",
                    c.display()
                )));
            }
            return Ok(Cow::Owned(bytes));
        }
    }
    if let Some(bytes) = embedded_rie(architecture) {
        return Ok(Cow::Borrowed(bytes));
    }
    Err(LocalError::User(format!(
        "Lambda RIE binary {name} not found. Set SAM_RS_RIE_DIR to a directory holding upstream's samcli/local/rapid binaries. Looked in: {:?}",
        candidates
    )))
}

fn hex_sha256(b: &[u8]) -> String {
    let d = Sha256::digest(b);
    d.iter().map(|x| format!("{x:02x}")).collect()
}

/// Upstream `--container-host-interface` accepts any address; sam-rs only publishes on
/// loopback so an emulated function is never reachable from the network.
pub fn check_loopback(interface: &str) -> Result<(), LocalError> {
    match interface.parse::<IpAddr>() {
        Ok(ip) if ip.is_loopback() => Ok(()),
        _ => Err(LocalError::User(format!(
            "--container-host-interface {interface} is not a loopback address; sam-rs only publishes container ports on loopback (e.g. 127.0.0.1)"
        ))),
    }
}

/// Which resolved address of `--container-host` to connect to: the first one in the family of
/// the interface the ports are published on (upstream connects with `AF_INET`; taking the
/// first address of any family polls `[::1]` on hosts that list it first for `localhost`).
pub fn container_addr(
    addrs: impl IntoIterator<Item = SocketAddr>,
    interface: &str,
) -> Option<SocketAddr> {
    let v6 = interface.parse::<IpAddr>().is_ok_and(|ip| ip.is_ipv6());
    addrs.into_iter().find(|a| a.is_ipv6() == v6)
}

/// `get_validated_container_client()`: the Docker or Finch client ([`crate::engine`]).
pub fn connect() -> Result<Docker, LocalError> {
    crate::engine::create_client().map(|c| c.docker)
}

/// The selected runtime's client for sam-rs's own cleanup, where upstream creates none (no
/// administrator-preference INFO lines, see [`crate::engine::existing_client`]).
pub fn connect_existing() -> Result<Docker, LocalError> {
    crate::engine::existing_client()
        .map(|c| c.docker)
        .map_err(|e| LocalError::User(e.message))
}

/// `LambdaImage._generate_dockerfile`.
pub fn generate_dockerfile(
    base_image: &str,
    layers: &[LayerVersion],
    architecture: &str,
) -> String {
    let rie = rapid_name(architecture);
    let rie_path = "/var/rapid/";
    let mut s = format!(
        "FROM {base_image}\nADD {rie} {rie_path}\nRUN mv {rie_path}{rie} {rie_path}aws-lambda-rie && chmod +x {rie_path}aws-lambda-rie\n"
    );
    for (idx, layer) in layers.iter().enumerate() {
        if idx == 0 {
            s += &format!("ADD {} /opt\n", layer.arn);
        } else {
            let stage = format!("/tmp/layer{idx}");
            s += &format!("ADD {} {stage}\n", layer.arn);
            s += &format!("RUN cp -rf {stage}/. /opt/ && rm -rf {stage}\n");
        }
    }
    s
}

/// `LambdaImage._generate_image_version`: tag for an overlay that bakes in layers.
pub fn layered_image_tag(layers: &[LayerVersion], runtime_image_tag: &str) -> String {
    let names: Vec<&str> = layers.iter().map(|l| l.arn.as_str()).collect();
    let h = hex_sha256(names.join("-").as_bytes());
    format!("samcli/lambda-{runtime_image_tag}-{}", &h[..25])
}

/// `get_docker_platform`.
pub fn docker_platform(architecture: &str) -> &'static str {
    if architecture == runtime::ARM64 {
        "linux/arm64"
    } else {
        "linux/amd64"
    }
}

/// What image to run for one function (`LambdaImage.build` inputs).
#[derive(Debug, Clone)]
pub struct ImageRequest<'a> {
    pub runtime: Option<&'a str>,
    pub packagetype: &'a str,
    pub imageuri: Option<&'a str>,
    pub layers: &'a [LayerVersion],
    pub architecture: &'a str,
    /// `--invoke-image` for this function (already resolved per function).
    pub invoke_image: Option<&'a str>,
    pub skip_pull_image: bool,
    pub force_image_build: bool,
    pub rie_dir: Option<&'a Path>,
    /// `--layer-cache-basedir` (resolved): where ARN layers are downloaded.
    pub layer_cache: &'a Path,
    /// `GetLayerVersion` for ARN layers; `None` refuses them (no session).
    pub layer_fetcher: Option<&'a crate::layers::LayerFetcher>,
    /// `--mount-symlinks` (symlinks in downloaded layer zips).
    pub mount_symlinks: bool,
}

/// `LambdaImage.build`: make sure the rapid overlay exists and return its tag.
///
/// shortcut: no remote-digest staleness check (`_check_base_image_is_current`) and no pruning
/// of old rapid images; an existing overlay is reused until `force_image_build`. Layers given by
/// ARN need a download from AWS and are refused (out of scope: no real AWS calls).
pub async fn ensure_image(docker: &Docker, req: &ImageRequest<'_>) -> Result<String, LocalError> {
    let arch = req.architecture;
    let (base, mut rapid, runtime_tag) = if req.packagetype == sam_providers::IMAGE {
        let base = req
            .invoke_image
            .or(req.imageuri)
            .ok_or_else(|| LocalError::User("ImageUri not provided".into()))?
            .to_string();
        let rapid = runtime::image_function_rapid(&base, arch);
        (base, rapid, String::new())
    } else {
        let rt = req
            .runtime
            .ok_or_else(|| LocalError::User("Runtime not provided for a Zip function".into()))?;
        let tag = runtime::image_name_tag(rt, arch);
        let (default_base, rapid) = runtime::zip_images(rt, arch);
        let base = req.invoke_image.map(str::to_string).unwrap_or(default_base);
        let rapid = if req.invoke_image.is_some() {
            let repo = base.split(':').next().unwrap_or(&base).replace('@', "");
            format!("{repo}:{}-{arch}", runtime::RAPID_IMAGE_TAG_PREFIX)
        } else {
            rapid
        };
        (base, rapid, tag)
    };
    let mut layers: Vec<LayerVersion> = Vec::new();
    if !req.layers.is_empty() && req.packagetype == sam_providers::ZIP {
        layers = crate::layers::download_all(
            req.layers,
            req.layer_cache,
            req.force_image_build,
            req.layer_fetcher,
            req.mount_symlinks,
        )
        .await?;
        rapid = layered_image_tag(&layers, &runtime_tag);
    }
    // An explicit image URI is never pulled (upstream sets skip_pull_image when `image`).
    let skip_pull = req.skip_pull_image || req.imageuri.is_some();
    let exists = docker.inspect_image(&rapid).await.is_ok();
    if !exists {
        tracing::info!("Local image was not found.");
    }
    // Local layers always rebuild (their content may have changed); downloaded ones are
    // pinned by version and reuse the image.
    let local_layers = req
        .layers
        .iter()
        .any(LayerVersion::is_defined_within_template);
    if exists && !req.force_image_build && !local_layers {
        return Ok(rapid);
    }
    let rie = find_rie(req.rie_dir, arch)?;
    let dockerfile = generate_dockerfile(&base, &layers, arch);
    let tar = build_context(&dockerfile, &rie, &rapid_name(arch), &layers)?;
    eprint!("Building image...");
    let opts = BuildImageOptions {
        dockerfile: "Dockerfile".into(),
        t: Some(rapid.clone()),
        rm: true,
        pull: if skip_pull { None } else { Some("true".into()) },
        platform: docker_platform(arch).into(),
        ..Default::default()
    };
    let mut stream = docker.build_image(opts, None, Some(bollard::body_full(tar.into())));
    let mut errors = Vec::new();
    // Finch reports a rebuild of an existing tag as an "image ... already exists" error or
    // stream line; upstream treats that build as successful.
    let already_exists = |m: &str| {
        let m = m.to_lowercase();
        m.contains("already exists") && m.contains("image")
    };
    let mut finch_already_exists = false;
    while let Some(item) = stream.next().await {
        eprint!(".");
        match item {
            Ok(info) => {
                if info.stream.as_deref().is_some_and(already_exists) {
                    finch_already_exists = true;
                }
                if let Some(e) = info.error {
                    finch_already_exists |= already_exists(&e);
                    errors.push(e);
                }
            }
            Err(e) => errors.push(e.to_string()),
        }
    }
    eprintln!();
    if finch_already_exists {
        tracing::info!("Finch reported image already exists - treating as successful build");
    } else if !errors.is_empty() {
        return Err(LocalError::Docker(format!(
            "Error building container image: {}",
            errors.join("; ")
        )));
    }
    Ok(rapid)
}

fn build_context(
    dockerfile: &str,
    rie: &[u8],
    rie_name: &str,
    layers: &[LayerVersion],
) -> Result<Vec<u8>, LocalError> {
    let mut b = tar::Builder::new(Vec::new());
    b.follow_symlinks(true);
    let mut h = tar::Header::new_gnu();
    h.set_size(dockerfile.len() as u64);
    h.set_mode(0o644);
    h.set_cksum();
    b.append_data(&mut h, "Dockerfile", dockerfile.as_bytes())?;
    // The verified bytes from `find_rie`, never re-read from disk. 0755 like upstream's
    // packaged file; the Dockerfile also `chmod +x`es it.
    let mut h = tar::Header::new_gnu();
    h.set_size(rie.len() as u64);
    h.set_mode(0o755);
    h.set_cksum();
    b.append_data(&mut h, rie_name, rie)?;
    for l in layers {
        let dir = l.codeuri.as_deref().unwrap_or_default();
        let p = Path::new(dir);
        if p.is_dir() {
            b.append_dir_all(&l.arn, p)?;
        } else if p.is_file() {
            return Err(LocalError::User(format!(
                "Layer {} content {dir} is an archive; unpack it or point ContentUri at a directory (archives are not supported yet)",
                l.arn
            )));
        } else {
            b.append_dir(&l.arn, std::env::temp_dir())?;
        }
    }
    Ok(b.into_inner()?)
}

/// Everything needed to create one Lambda container (`LambdaContainer.__init__` result).
/// `Debug` prints the keys of `env` only: its values carry the invoke's AWS credentials and
/// the function's environment (r24 F05).
#[derive(Clone, Default)]
pub struct ContainerSpec {
    pub image: String,
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    pub working_dir: String,
    /// Host directory mounted read-only at `/var/task` (ZIP functions).
    pub code_dir: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
    pub memory_mb: Option<i64>,
    /// Container port -> host port, besides RIE's 8080 (debug ports).
    pub exposed_ports: BTreeMap<u16, u16>,
    pub extra_volumes: Vec<String>,
    pub security_opt: Vec<String>,
    pub cap_add: Vec<String>,
    pub extra_hosts: Vec<String>,
    pub dns: Vec<String>,
    pub labels: HashMap<String, String>,
    pub network: Option<String>,
    pub container_host: String,
    pub container_host_interface: String,
    /// A durable function's container (`DurableLambdaContainer.create`): created directly on
    /// this network under [`Self::network_host`] as its name and hostname, so the durable
    /// emulator reaches it by that name.
    pub durable_network: Option<String>,
    /// The name the emulator calls the container by (set with [`Self::durable_network`]).
    pub network_host: Option<String>,
}

impl std::fmt::Debug for ContainerSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContainerSpec")
            .field("image", &self.image)
            .field("entrypoint", &self.entrypoint)
            .field("cmd", &self.cmd)
            .field("working_dir", &self.working_dir)
            .field("code_dir", &self.code_dir)
            .field("env", &crate::env_vars::keys(self.env.keys()))
            .field("memory_mb", &self.memory_mb)
            .field("exposed_ports", &self.exposed_ports)
            .field("extra_volumes", &self.extra_volumes)
            .field("security_opt", &self.security_opt)
            .field("cap_add", &self.cap_add)
            .field("extra_hosts", &self.extra_hosts)
            .field("dns", &self.dns)
            .field("labels", &self.labels)
            .field("network", &self.network)
            .field("container_host", &self.container_host)
            .field("container_host_interface", &self.container_host_interface)
            .field("durable_network", &self.durable_network)
            .field("network_host", &self.network_host)
            .finish()
    }
}

/// A created (and maybe running) Lambda container.
#[derive(Debug)]
pub struct LambdaContainer {
    pub id: String,
    pub host_port: u16,
    pub container_host: String,
    /// `container_host` resolved with [`container_addr`]; every connection goes here.
    pub addr: SocketAddr,
    logs: Option<tokio::task::JoinHandle<()>>,
    /// The name the durable emulator invokes it by (a durable function on the emulator's
    /// network).
    pub network_host: Option<String>,
    /// Signalled when the log stream shows a `REPORT RequestId:` line (upstream's
    /// `wait_for_result` waits for it before returning).
    report: Arc<tokio::sync::Notify>,
}

/// The host port Docker published for container port `cport/tcp`, from the started
/// container's `NetworkSettings.Ports`.
pub fn published_port(info: &bollard::models::ContainerInspectResponse, cport: u16) -> Option<u16> {
    info.network_settings
        .as_ref()?
        .ports
        .as_ref()?
        .get(&format!("{cport}/tcp"))?
        .as_ref()?
        .iter()
        .find_map(|b| b.host_port.as_deref()?.parse().ok())
        .filter(|p| *p != 0)
}

/// Where container output goes (`--log-file` or the terminal's stderr).
pub type LogSink = Arc<Mutex<Box<dyn std::io::Write + Send>>>;

impl LambdaContainer {
    /// `Container.create` (+ network connect).
    pub async fn create(docker: &Docker, spec: &ContainerSpec) -> Result<Self, LocalError> {
        check_loopback(&spec.container_host_interface)?;
        check_network(spec.network.as_deref())?;
        // RIE's port is published with no host port: Docker picks a free one when the
        // container starts and [`Self::start`] reads it back. A port picked here and bound by
        // Docker later could be taken in between.
        let host = spec.container_host.as_str();
        let addr = tokio::net::lookup_host((host, 0))
            .await
            .ok()
            .and_then(|a| container_addr(a, &spec.container_host_interface))
            .ok_or_else(|| {
                LocalError::User(format!(
                    "--container-host {host} does not resolve to an address of the family of --container-host-interface {}",
                    spec.container_host_interface
                ))
            })?;
        let mut port_bindings: HashMap<String, Option<Vec<PortBinding>>> = HashMap::new();
        let mut exposed: HashMap<String, HashMap<(), ()>> = HashMap::new();
        // `hport: None` is an empty HostPort: Docker's choice (`-p <interface>::<cport>`).
        let mut bind = |cport: u16, hport: Option<u16>| {
            let key = format!("{cport}/tcp");
            exposed.insert(key.clone(), HashMap::new());
            port_bindings.insert(
                key,
                Some(vec![PortBinding {
                    host_ip: Some(spec.container_host_interface.clone()),
                    host_port: Some(hport.map(|p| p.to_string()).unwrap_or_default()),
                }]),
            );
        };
        bind(RAPID_PORT_CONTAINER, None);
        // Debug ports are the user's `--debug-port` numbers, published as given.
        for (c, h) in &spec.exposed_ports {
            bind(*c, Some(*h));
        }
        let mut binds = Vec::new();
        if let Some(code) = &spec.code_dir {
            binds.push(format!(
                "{}:{LAMBDA_WORKING_DIR}:ro,delegated",
                code.to_string_lossy()
            ));
        }
        binds.extend(spec.extra_volumes.iter().cloned());
        let host_config = HostConfig {
            binds: Some(binds),
            port_bindings: Some(port_bindings),
            memory: spec.memory_mb.map(|m| m * 1024 * 1024),
            extra_hosts: (!spec.extra_hosts.is_empty()).then(|| spec.extra_hosts.clone()),
            dns: (!spec.dns.is_empty()).then(|| spec.dns.clone()),
            security_opt: (!spec.security_opt.is_empty()).then(|| spec.security_opt.clone()),
            cap_add: (!spec.cap_add.is_empty()).then(|| spec.cap_add.clone()),
            network_mode: spec.durable_network.clone(),
            ..Default::default()
        };
        let body = ContainerCreateBody {
            image: Some(spec.image.clone()),
            cmd: Some(spec.cmd.clone()),
            entrypoint: (!spec.entrypoint.is_empty()).then(|| spec.entrypoint.clone()),
            working_dir: Some(spec.working_dir.clone()),
            env: Some(spec.env.iter().map(|(k, v)| format!("{k}={v}")).collect()),
            labels: Some(spec.labels.clone()),
            exposed_ports: Some(exposed),
            tty: Some(false),
            host_config: Some(host_config),
            hostname: spec.network_host.clone(),
            ..Default::default()
        };
        // Registered under its name before the create request goes out, and created on a
        // task of its own: dropping this future (Ctrl-C, SIGTERM) cannot lose the container,
        // and [`cleanup_all`] waits for the task before removing it.
        let name = spec
            .network_host
            .clone()
            .unwrap_or_else(registry::next_name);
        // `Container.docker_client`: each container validates the runtime again.
        crate::engine::replay_admin_logs();
        let id = registry::create_named(name, body).await?;
        tracing::info!("SAM_CONTAINER_ID: {id}");
        if let Some(net) = &spec.network {
            let req = bollard::models::NetworkConnectRequest {
                container: Some(id.clone()),
                ..Default::default()
            };
            if let Err(e) = docker.connect_network(net, req).await {
                let _ = remove(docker, &id).await;
                return Err(LocalError::User(format!(
                    "Specified docker network {net} could not be used: {e}"
                )));
            }
        }
        Ok(LambdaContainer {
            id,
            // Set by `start` from the port Docker published.
            host_port: 0,
            container_host: spec.container_host.clone(),
            addr,
            network_host: spec.network_host.clone(),
            logs: None,
            report: Arc::new(tokio::sync::Notify::new()),
        })
    }

    /// Start the container and stream its stdout+stderr into `sink` (upstream writes both
    /// to the stderr stream).
    ///
    /// Attached after the start, with `logs` (the output so far), as upstream's
    /// `wait_for_logs`: finch-daemon's attach to a container that is not running yet ends
    /// with no output (only the 101 upgrade), so attaching first lost every log line there.
    pub async fn start(&mut self, docker: &Docker, sink: LogSink) -> Result<(), LocalError> {
        // The process is exiting and its cleanup is removing this container: starting it
        // now would only race that removal.
        if registry::is_closed() {
            return Err(LocalError::Docker(
                "Container start skipped: sam is shutting down".into(),
            ));
        }
        docker
            .start_container(
                &self.id,
                None::<bollard::query_parameters::StartContainerOptions>,
            )
            .await
            .map_err(|e| LocalError::Docker(e.to_string()))?;
        let attach = docker
            .attach_container(
                &self.id,
                Some(AttachContainerOptions {
                    stream: true,
                    logs: true,
                    stdout: true,
                    stderr: true,
                    ..Default::default()
                }),
            )
            .await
            .map_err(|e| LocalError::Docker(e.to_string()))?;
        let info = docker
            .inspect_container(
                &self.id,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
            .map_err(|e| LocalError::Docker(e.to_string()))?;
        let port = published_port(&info, RAPID_PORT_CONTAINER).ok_or_else(|| {
            LocalError::Docker(format!(
                "container {} has no published host port for {RAPID_PORT_CONTAINER}/tcp",
                self.id
            ))
        })?;
        self.host_port = port;
        self.addr.set_port(port);
        let mut out = attach.output;
        let report = self.report.clone();
        self.logs = Some(tokio::spawn(async move {
            while let Some(Ok(chunk)) = out.next().await {
                // `_handle_data_writing`: RIE stack traces use `\r` between lines; upstream
                // prints them as line breaks.
                let bytes: Vec<u8> = chunk
                    .into_bytes()
                    .iter()
                    .map(|&b| if b == b'\r' { b'\n' } else { b })
                    .collect();
                if let Ok(mut w) = sink.lock() {
                    let _ = w.write_all(&bytes);
                    let _ = w.flush();
                }
                if bytes.windows(17).any(|w| w == b"REPORT RequestId:") {
                    report.notify_one();
                }
            }
        }));
        Ok(())
    }

    /// `_wait_for_socket_connection`: poll until RIE's port accepts connections.
    pub async fn wait_for_socket(&self) -> Result<(), LocalError> {
        let limit: f64 = std::env::var("SAM_CLI_CONTAINER_CONNECTION_TIMEOUT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(20.0);
        let start = Instant::now();
        let addr = self.addr;
        loop {
            let probe = tokio::net::TcpStream::connect(addr);
            if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_millis(200), probe).await {
                return Ok(());
            }
            if start.elapsed().as_secs_f64() > limit {
                return Err(LocalError::ConnectionTimeout(format!(
                    "Timed out while attempting to establish a connection to the container. You can increase this timeout by setting the SAM_CLI_CONTAINER_CONNECTION_TIMEOUT environment variable. The current timeout is {limit} (seconds)."
                )));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// POST the event to RIE (`_make_http_request`, retried 3x as upstream's `@retry`).
    /// Returns the raw body and whether it is an image.
    pub async fn invoke_http(
        &self,
        event: &str,
        tenant_id: Option<&str>,
    ) -> Result<(Vec<u8>, bool), LocalError> {
        let url = format!(
            "http://{}:{}/2015-03-31/functions/function/invocations",
            self.container_host, self.host_port
        );
        // Pin the address `wait_for_socket` checked; the Host header keeps the name.
        let client = reqwest::Client::builder()
            .resolve(&self.container_host, self.addr)
            .connect_timeout(Duration::from_secs(1))
            .no_proxy()
            .build()
            .map_err(|e| LocalError::Docker(e.to_string()))?;
        let mut delay = 0.05f64;
        for _ in 0..3 {
            let mut rq = client
                .post(&url)
                .header("Content-Type", "application/json")
                .body(event.as_bytes().to_vec());
            if let Some(t) = tenant_id {
                rq = rq.header("X-Amz-Tenant-Id", t);
            }
            match rq.send().await {
                Ok(resp) => {
                    let is_image = resp
                        .headers()
                        .get("Content-Type")
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|c| c.contains("image"));
                    match resp.bytes().await {
                        Ok(b) => return Ok((b.to_vec(), is_image)),
                        Err(e) => tracing::debug!("RIE read failed: {e}"),
                    }
                }
                Err(e) => tracing::debug!("RIE request failed: {e}"),
            }
            delay *= 2.0;
            tokio::time::sleep(Duration::from_secs_f64(delay)).await;
        }
        Err(LocalError::NoResponse)
    }

    /// `ContainerManager.stop`: with `shutdown_event` (`--shutdown`) the container gets
    /// `docker stop` first (SIGTERM, 3 s before SIGKILL: the runtime and its extensions see
    /// the SHUTDOWN event); without it the container is only force-removed, as upstream.
    /// The log stream then drains.
    pub async fn stop_and_remove(
        &mut self,
        docker: &Docker,
        shutdown_event: bool,
    ) -> Result<(), LocalError> {
        if shutdown_event {
            let _ = docker
                .stop_container(
                    &self.id,
                    Some(StopContainerOptions {
                        t: Some(3),
                        ..Default::default()
                    }),
                )
                .await;
            if let Some(h) = self.logs.take() {
                let _ = tokio::time::timeout(Duration::from_secs(2), h).await;
            }
            return remove(docker, &self.id).await;
        }
        let r = remove(docker, &self.id).await;
        if let Some(h) = self.logs.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), h).await;
        }
        r
    }

    /// Wait (at most `limit`) until the invoke's `REPORT` log line has been written, so the
    /// logs of a warm container's invoke come out before what follows it.
    pub async fn wait_for_report(&self, limit: Duration) {
        let _ = tokio::time::timeout(limit, self.report.notified()).await;
    }

    /// `ContainerAnalyzer.inspect().out_of_memory`.
    pub async fn oom_killed(&self, docker: &Docker) -> bool {
        docker
            .inspect_container(
                &self.id,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
            .ok()
            .and_then(|i| i.state)
            .and_then(|s| s.oom_killed)
            .unwrap_or(false)
    }
}

/// Force-remove a container and, once Docker confirms it is gone, drop it from the registry.
/// On an error the container stays registered, so [`cleanup_all`] and the exit sweep still
/// see it.
pub async fn remove(docker: &Docker, id: &str) -> Result<(), LocalError> {
    let r = remove_unregistered(docker, id).await;
    if r.is_ok() {
        registry::forget(id);
    }
    r
}

/// How long a removal another task started may take before it is retried.
const REMOVAL_IN_PROGRESS_LIMIT: Duration = Duration::from_secs(10);
/// Tries of the remove request (other errors, e.g. a kill timeout under load, or a 500).
const REMOVE_TRIES: u32 = 3;

/// Force-remove `id`; `Ok` only when it is gone (removed now, already absent, or removed by a
/// concurrent request that was seen to finish).
async fn remove_unregistered(docker: &Docker, id: &str) -> Result<(), LocalError> {
    remove_until_gone(docker, id, REMOVAL_IN_PROGRESS_LIMIT).await
}

async fn remove_until_gone(
    docker: &Docker,
    id: &str,
    in_progress_limit: Duration,
) -> Result<(), LocalError> {
    let mut last = String::new();
    for attempt in 0..REMOVE_TRIES {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(250 << (attempt - 1))).await;
        }
        match docker
            .remove_container(
                id,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await
        {
            Ok(()) => return Ok(()),
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => return Ok(()),
            // Another task's removal is in flight (409 "removal of container ... is already
            // in progress"). Not gone yet: wait until Docker says so, as that request may still
            // fail or lose its client when this process exits.
            Err(e) if e.to_string().contains("is already in progress") => {
                if wait_until_gone(docker, id, in_progress_limit).await {
                    return Ok(());
                }
                last = e.to_string();
            }
            Err(e) => last = e.to_string(),
        }
    }
    Err(LocalError::Docker(last))
}

/// Poll `inspect` until the container is gone (404), at most `limit`.
async fn wait_until_gone(docker: &Docker, id: &str, limit: Duration) -> bool {
    let start = Instant::now();
    loop {
        match docker
            .inspect_container(
                id,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
        {
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => return true,
            _ if start.elapsed() >= limit => return false,
            _ => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

/// Image config (`Entrypoint`, `Cmd`, `WorkingDir`) for IMAGE functions (`get_config`).
pub async fn image_config(docker: &Docker, image: &str) -> Option<bollard::models::ImageConfig> {
    docker
        .inspect_image(image)
        .await
        .ok()
        .and_then(|i| i.config)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// r24 F05: `Debug` of a container spec lists the env keys, never their values.
    #[test]
    fn container_spec_debug_hides_env_values() {
        let mut spec = ContainerSpec {
            image: "public.ecr.aws/lambda/python:3.12".into(),
            ..Default::default()
        };
        spec.env
            .insert("AWS_SECRET_ACCESS_KEY".into(), "fake-secret-value".into());
        spec.env
            .insert("DB_PASSWORD".into(), "fake-db-value".into());
        let out = format!("{spec:?}");
        assert!(!out.contains("fake-"), "{out}");
        assert!(
            out.contains(r#"env: ["AWS_SECRET_ACCESS_KEY", "DB_PASSWORD"]"#),
            "{out}"
        );
        assert!(out.contains("public.ecr.aws/lambda/python:3.12"), "{out}");
    }

    #[test]
    fn host_and_container_networks_are_refused() {
        assert!(check_network(None).is_ok());
        assert!(check_network(Some("my-net")).is_ok());
        assert!(check_network(Some("host")).is_err());
        assert!(check_network(Some("container:abc123")).is_err());
    }

    #[test]
    fn dockerfile_matches_upstream() {
        let l = |n: &str| LayerVersion {
            arn: n.into(),
            codeuri: Some("x".into()),
            compatible_runtimes: None,
            metadata: None,
            stack_path: String::new(),
        };
        assert_eq!(
            generate_dockerfile("public.ecr.aws/lambda/python:3.9-x86_64", &[l("layer1"), l("layer2")], "x86_64"),
            "FROM public.ecr.aws/lambda/python:3.9-x86_64\n\
             ADD aws-lambda-rie-x86_64 /var/rapid/\n\
             RUN mv /var/rapid/aws-lambda-rie-x86_64 /var/rapid/aws-lambda-rie && chmod +x /var/rapid/aws-lambda-rie\n\
             ADD layer1 /opt\n\
             ADD layer2 /tmp/layer1\n\
             RUN cp -rf /tmp/layer1/. /opt/ && rm -rf /tmp/layer1\n"
        );
        let t = layered_image_tag(&[l("a"), l("b")], "python:3.13-x86_64");
        assert!(t.starts_with("samcli/lambda-python:3.13-x86_64-"));
        assert_eq!(t.len(), "samcli/lambda-python:3.13-x86_64-".len() + 25);
    }

    #[test]
    fn only_loopback_interfaces() {
        assert!(check_loopback("127.0.0.1").is_ok());
        assert!(check_loopback("::1").is_ok());
        assert!(check_loopback("0.0.0.0").is_err());
        assert!(check_loopback("::").is_err());
        assert!(check_loopback("192.168.1.5").is_err());
        assert!(check_loopback("localhost").is_err());
    }

    /// F4: Debian/Ubuntu/macOS resolve `localhost` to `::1` first, but ports are published on
    /// the (IPv4) interface; upstream's socket check uses `AF_INET`.
    #[test]
    fn container_addr_matches_the_published_interface_family() {
        let v6: SocketAddr = "[::1]:4000".parse().unwrap();
        let v4: SocketAddr = "127.0.0.1:4000".parse().unwrap();
        assert_eq!(container_addr([v6, v4], "127.0.0.1"), Some(v4));
        assert_eq!(container_addr([v4, v6], "::1"), Some(v6));
        assert_eq!(container_addr([v6], "127.0.0.1"), None);
    }

    /// RIE's host port comes from Docker (published with no host port), read back from the
    /// started container.
    #[test]
    fn published_port_reads_the_started_containers_binding() {
        use bollard::models::{ContainerInspectResponse, NetworkSettings};
        let info = |ports: Vec<(&str, Option<&str>)>| ContainerInspectResponse {
            network_settings: Some(NetworkSettings {
                ports: Some(
                    ports
                        .into_iter()
                        .map(|(k, p)| {
                            let b = PortBinding {
                                host_ip: Some("127.0.0.1".into()),
                                host_port: p.map(str::to_owned),
                            };
                            (k.to_owned(), Some(vec![b]))
                        })
                        .collect(),
                ),
                ..Default::default()
            }),
            ..Default::default()
        };
        let i = info(vec![
            ("8080/tcp", Some("49153")),
            ("5858/tcp", Some("5858")),
        ]);
        assert_eq!(published_port(&i, 8080), Some(49153));
        assert_eq!(published_port(&i, 5858), Some(5858));
        assert_eq!(published_port(&i, 9000), None);
        for unset in [Some(""), Some("0"), None] {
            assert_eq!(published_port(&info(vec![("8080/tcp", unset)]), 8080), None);
        }
        assert_eq!(
            published_port(&ContainerInspectResponse::default(), 8080),
            None
        );
    }

    #[test]
    fn rie_hash_is_checked() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("aws-lambda-rie-x86_64"), b"not rie").unwrap();
        let e = find_rie(Some(d.path()), "x86_64").unwrap_err();
        assert!(e.to_string().contains("expected 5ccd1df1"), "{e}");
    }

    #[cfg(feature = "bundled-rie")]
    #[test]
    fn embedded_bytes_match_the_pinned_sha256() {
        assert_eq!(EMBEDDED_RIE.len(), RIE_SHA256.len());
        for (arch, hash) in RIE_SHA256 {
            let bytes = embedded_rie(arch).unwrap();
            assert_eq!(hex_sha256(bytes), *hash, "{arch}");
        }
    }

    /// Plant `bytes` as `<dir>/aws-lambda-rie-x86_64`.
    fn plant(dir: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("aws-lambda-rie-x86_64"), bytes).unwrap();
    }

    #[cfg(feature = "bundled-rie")]
    #[test]
    fn lookup_order_caller_dir_then_env_dir_then_embedded() {
        let x86 = embedded_rie("x86_64").unwrap();
        let d = tempfile::tempdir().unwrap();
        let (caller, env) = (d.path().join("c"), d.path().join("e"));
        plant(&caller, x86);
        plant(&env, x86);
        let find = |c: Option<&Path>, e: Option<&Path>| find_rie_in(c, e, "x86_64");
        // An override comes back as the bytes read from disk, the embedded copy as a borrow.
        assert!(matches!(
            find(Some(&caller), Some(&env)).unwrap(),
            Cow::Owned(_)
        ));
        assert!(matches!(find(None, None).unwrap(), Cow::Borrowed(_)));
        // The caller's dir wins over the env dir: tamper with env, caller still succeeds.
        std::fs::write(env.join("aws-lambda-rie-x86_64"), b"tampered").unwrap();
        assert_eq!(&*find(Some(&caller), Some(&env)).unwrap(), x86);
        // The env override is hash-checked and never falls back to the embedded copy.
        let e = find(None, Some(&env)).unwrap_err();
        assert!(e.to_string().contains("expected 5ccd1df1"), "{e}");
        // A directory without the file falls through to the next source.
        let empty = d.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        assert!(matches!(
            find(Some(&empty), None).unwrap(),
            Cow::Borrowed(_)
        ));
        // arm64 comes from its own embedded binary.
        let arm = find_rie_in(None, None, "arm64").unwrap();
        assert_eq!(hex_sha256(&arm), RIE_SHA256[1].1);
        // Nothing is written anywhere: there is no cache.
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn override_bytes_are_the_verified_bytes() {
        // The bytes handed to the build context are the ones hashed, so replacing the file
        // after the check does not change what is sent.
        let d = tempfile::tempdir().unwrap();
        let good = d.path().join("good");
        let bytes = match embedded_rie("x86_64") {
            Some(b) => b.to_vec(),
            None => return, // feature off: no known-good bytes to plant
        };
        plant(&good, &bytes);
        let got = find_rie_in(Some(&good), None, "x86_64").unwrap();
        std::fs::write(good.join("aws-lambda-rie-x86_64"), b"swapped").unwrap();
        let tar = build_context("FROM x\n", &got, "aws-lambda-rie-x86_64", &[]).unwrap();
        let mut ar = tar::Archive::new(tar.as_slice());
        let mut found = false;
        for e in ar.entries().unwrap() {
            let mut e = e.unwrap();
            if e.path().unwrap().to_str() == Some("aws-lambda-rie-x86_64") {
                assert_eq!(e.header().mode().unwrap(), 0o755);
                let mut v = Vec::new();
                std::io::Read::read_to_end(&mut e, &mut v).unwrap();
                assert_eq!(hex_sha256(&v), RIE_SHA256[0].1);
                found = true;
            }
        }
        assert!(found);
    }

    #[test]
    fn unreadable_override_names_the_path() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("aws-lambda-rie-x86_64");
        // An unreadable override is an error that names the file (root can read it anyway,
        // so the check only runs when the read really fails).
        std::fs::write(&p, b"x").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
            if std::fs::read(&p).is_err() {
                let e = find_rie_in(Some(d.path()), None, "x86_64").unwrap_err();
                let s = e.to_string();
                assert!(s.contains(&p.display().to_string()), "{s}");
                assert!(s.contains("SAM_RS_RIE_DIR"), "{s}");
            }
        }
    }

    #[cfg(not(feature = "bundled-rie"))]
    #[test]
    fn without_bundled_rie_the_error_is_unchanged() {
        let d = tempfile::tempdir().unwrap();
        let e = find_rie_in(Some(d.path()), None, "x86_64").unwrap_err();
        assert!(
            e.to_string().starts_with(
                "Lambda RIE binary aws-lambda-rie-x86_64 not found. Set SAM_RS_RIE_DIR to a directory holding upstream's samcli/local/rapid binaries. Looked in: "
            ),
            "{e}"
        );
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
    }

    /// A fake Docker daemon on a unix socket, for the removal race (review r12 M3). One
    /// container, `name`: the first DELETE answers 409 "already in progress" (another task's
    /// removal) and does not remove it; `inspect` and the list show it until a DELETE succeeds.
    /// `steal` = the other removal never finishes (its client went away), so only a later
    /// DELETE of ours removes it.
    #[cfg(unix)]
    mod fake_docker {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        #[derive(Default)]
        pub struct State {
            pub present: AtomicBool,
            pub deletes: AtomicUsize,
            /// The other removal (the one the 409 reports) completes.
            pub other_finishes: AtomicBool,
            pub log: Mutex<Vec<String>>,
        }

        pub fn serve(dir: &std::path::Path, name: &'static str) -> (bollard::Docker, Arc<State>) {
            let sock = dir.join("docker.sock");
            let l = tokio::net::UnixListener::bind(&sock).unwrap();
            let st = Arc::new(State::default());
            st.present.store(true, Ordering::SeqCst);
            let s = st.clone();
            tokio::spawn(async move {
                while let Ok((mut c, _)) = l.accept().await {
                    let s = s.clone();
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        loop {
                            // One request head (none of these carry a body).
                            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                let mut b = [0u8; 4096];
                                match c.read(&mut b).await {
                                    Ok(0) | Err(_) => return,
                                    Ok(n) => buf.extend_from_slice(&b[..n]),
                                }
                            }
                            let end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                            let head = String::from_utf8_lossy(&buf[..end]).to_string();
                            buf.drain(..end);
                            let line = head.lines().next().unwrap_or("").to_string();
                            s.log.lock().unwrap().push(line.clone());
                            let (status, body) = answer(&s, &line, name);
                            let r = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                                body.len()
                            );
                            if c.write_all(r.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    });
                }
            });
            let d = bollard::Docker::connect_with_unix(
                sock.to_str().unwrap(),
                10,
                bollard::API_DEFAULT_VERSION,
            )
            .unwrap();
            (d, st)
        }

        fn answer(s: &State, line: &str, name: &str) -> (&'static str, String) {
            let present = s.present.load(Ordering::SeqCst);
            let missing = || {
                (
                    "404 Not Found",
                    format!(r#"{{"message":"No such container: {name}"}}"#),
                )
            };
            if line.starts_with("DELETE ") && line.contains(&format!("/containers/{name}")) {
                if !present {
                    return missing();
                }
                if s.deletes.fetch_add(1, Ordering::SeqCst) == 0 {
                    if s.other_finishes.load(Ordering::SeqCst) {
                        s.present.store(false, Ordering::SeqCst);
                    }
                    return (
                        "409 Conflict",
                        format!(
                            r#"{{"message":"removal of container {name} is already in progress"}}"#
                        ),
                    );
                }
                s.present.store(false, Ordering::SeqCst);
                return ("204 No Content", String::new());
            }
            if line.starts_with("GET ") && line.contains(&format!("/containers/{name}/json")) {
                if !present {
                    return missing();
                }
                return ("200 OK", format!(r#"{{"Id":"{name}","Name":"/{name}"}}"#));
            }
            if line.starts_with("GET ") && line.contains("/containers/json") {
                let list = if present {
                    format!(r#"[{{"Id":"{name}","Names":["/{name}"]}}]"#)
                } else {
                    "[]".into()
                };
                return ("200 OK", list);
            }
            (
                "500 Internal Server Error",
                r#"{"message":"unexpected"}"#.into(),
            )
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remove_is_ok_only_once_the_container_is_gone() {
        use std::sync::atomic::Ordering::SeqCst;
        let d = tempfile::tempdir().unwrap();
        let limit = Duration::from_millis(300);
        // The other removal finishes: the 409 is followed by inspect polls until 404, and
        // no second DELETE is needed.
        let name = "sam-rs-fake-finishes";
        let (docker, st) = fake_docker::serve(&d.path().join("a").tap_mkdir(), name);
        st.other_finishes.store(true, SeqCst);
        remove_until_gone(&docker, name, limit).await.unwrap();
        assert_eq!(st.deletes.load(SeqCst), 1);
        let log = st.log.lock().unwrap().clone();
        assert!(
            log.iter()
                .any(|l| l.contains(&format!("/containers/{name}/json"))),
            "inspect polled after the 409: {log:?}"
        );
        // The other removal never finishes (its client went away): inspect keeps showing
        // the container, the bounded wait gives up, and our retried DELETE removes it.
        let name = "sam-rs-fake-stalls";
        let (docker, st) = fake_docker::serve(&d.path().join("b").tap_mkdir(), name);
        remove_until_gone(&docker, name, limit).await.unwrap();
        assert!(!st.present.load(SeqCst));
        assert_eq!(st.deletes.load(SeqCst), 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exit_sweep_removes_a_container_a_409_left_behind() {
        use std::sync::atomic::Ordering::SeqCst;
        let d = tempfile::tempdir().unwrap();
        let name = "sam-rs-fake-sweep";
        let (docker, st) = fake_docker::serve(&d.path().join("a").tap_mkdir(), name);
        // The 409 already happened (before this fix it counted as removed, and the
        // container outlived the process). The sweep sees it still listed and removes it.
        st.deletes.store(1, SeqCst);
        let names = std::collections::HashSet::from([name.to_string()]);
        let left = sweep(&docker, &names, Duration::from_secs(5)).await;
        assert!(left.is_empty(), "{left:?}");
        assert!(!st.present.load(SeqCst));
        // A name this process never registered is never removed, even when listed.
        let (docker, st) = fake_docker::serve(&d.path().join("b").tap_mkdir(), "sam-rs-other");
        st.deletes.store(1, SeqCst);
        let left = sweep(&docker, &names, Duration::from_secs(1)).await;
        assert!(left.is_empty(), "{left:?}");
        assert!(st.present.load(SeqCst));
        assert_eq!(st.deletes.load(SeqCst), 1);
    }

    trait TapMkdir {
        fn tap_mkdir(self) -> PathBuf;
    }
    impl TapMkdir for PathBuf {
        fn tap_mkdir(self) -> PathBuf {
            std::fs::create_dir_all(&self).unwrap();
            self
        }
    }
}

/// Remove every Lambda container this process created and has not removed yet, all at once
/// (`force`, no graceful stop). Creates still in flight are waited for first (at most 120 s),
/// so a container whose create raced a signal is removed too. Call on every exit path: signal,
/// error and normal exit (see [`shutdown_all`]). No Docker connection is made when nothing
/// is registered.
pub async fn cleanup_all() {
    if registry::is_empty() {
        return;
    }
    let Ok(docker) = connect_existing() else {
        return;
    };
    registry::wait_for_creates(Duration::from_secs(120)).await;
    let names = registry::names();
    let removals = names.iter().map(|n| remove(&docker, n));
    for (n, r) in names
        .iter()
        .zip(futures_util::future::join_all(removals).await)
    {
        if let Err(e) = r {
            tracing::warn!("Could not remove container {n}: {e}");
        }
    }
}

/// [`cleanup_all`] for a process that is exiting: afterwards no new container is created, so
/// an invoke still running cannot start one behind the cleanup.
///
/// It ends with a sweep: the daemon is asked for every container under a name this process
/// ever registered, and those are removed until none is left (or [`SWEEP_LIMIT`] passes).
/// That catches a create that failed client-side but succeeded in the daemon, and a removal
/// that another task started and the daemon did not finish.
pub async fn shutdown_all() {
    registry::close();
    cleanup_all().await;
    let ever = registry::ever();
    if ever.is_empty() {
        return;
    }
    let Ok(docker) = connect_existing() else {
        return;
    };
    sweep(&docker, &ever, SWEEP_LIMIT).await;
}

/// Bound on the exit sweep of [`shutdown_all`].
pub const SWEEP_LIMIT: Duration = Duration::from_secs(15);

/// Remove every container named in `names` that the daemon still lists, until it lists none
/// or `limit` passes. Returns the names still present at the end (empty: all gone).
pub async fn sweep(
    docker: &Docker,
    names: &std::collections::HashSet<String>,
    limit: Duration,
) -> Vec<String> {
    let start = Instant::now();
    loop {
        let left = match listed(docker, names).await {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!("Could not list containers to clean up: {e}");
                return names.iter().cloned().collect();
            }
        };
        if left.is_empty() {
            return left;
        }
        if start.elapsed() >= limit {
            for n in &left {
                tracing::warn!("Could not remove container {n}");
            }
            return left;
        }
        let removals = left.iter().map(|n| remove(docker, n));
        futures_util::future::join_all(removals).await;
    }
}

/// The names in `names` the daemon lists (running or not). The server-side filter only narrows
/// the reply (`sam-rs-<pid>-` and the exact durable names); membership in `names` decides, so a
/// container of another process that reused this pid is never touched.
async fn listed(
    docker: &Docker,
    names: &std::collections::HashSet<String>,
) -> Result<Vec<String>, bollard::errors::Error> {
    let prefix = format!("sam-rs-{}-", std::process::id());
    let mut filter: Vec<String> = vec![format!("^/{prefix}")];
    filter.extend(
        names
            .iter()
            .filter(|n| !n.starts_with(&prefix))
            .map(|n| format!("^/{n}$")),
    );
    let list = docker
        .list_containers(Some(bollard::query_parameters::ListContainersOptions {
            all: true,
            filters: Some(HashMap::from([("name".to_string(), filter)])),
            ..Default::default()
        }))
        .await?;
    let mut left: Vec<String> = list
        .into_iter()
        .flat_map(|c| c.names.unwrap_or_default())
        .map(|n| n.trim_start_matches('/').to_string())
        .filter(|n| names.contains(n))
        .collect();
    left.sort();
    left.dedup();
    Ok(left)
}

/// Every container [`LambdaContainer::create`] makes: its name (chosen before the create
/// request, so an interrupted create can still be found) and, once known, its id.
pub mod registry {
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{LazyLock, Mutex};
    use std::time::Duration;

    use bollard::models::ContainerCreateBody;

    use crate::LocalError;

    /// name -> id (`None` while the create request is in flight).
    static LIVE: LazyLock<Mutex<HashMap<String, Option<String>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    static SEQ: AtomicU64 = AtomicU64::new(0);
    /// Set by [`super::cleanup_all`]: the process is exiting, no new container may start.
    static CLOSED: AtomicBool = AtomicBool::new(false);

    /// Every name this process registered, removed or not (the exit sweep's list).
    static EVER: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

    pub fn close() {
        CLOSED.store(true, Ordering::SeqCst);
    }

    /// The process is exiting ([`close`]): no container may be created or started.
    pub fn is_closed() -> bool {
        CLOSED.load(Ordering::SeqCst)
    }

    /// Every name ever registered by this process.
    pub fn ever() -> HashSet<String> {
        EVER.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn live() -> std::sync::MutexGuard<'static, HashMap<String, Option<String>>> {
        LIVE.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A name unique to this process and call: `sam-rs-<pid>-<seq>-<nanos>`.
    pub fn next_name() -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        format!(
            "sam-rs-{}-{}-{nanos:08x}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        )
    }

    /// Create the container on its own task, registered before the request goes out.
    pub async fn create(body: ContainerCreateBody) -> Result<String, LocalError> {
        create_named(next_name(), body).await
    }

    /// [`create`] under a name the caller chose (unique to this process).
    pub async fn create_named(
        name: String,
        body: ContainerCreateBody,
    ) -> Result<String, LocalError> {
        {
            let mut m = live();
            if CLOSED.load(Ordering::SeqCst) {
                return Err(LocalError::Docker(
                    "Container creation skipped: sam is shutting down".into(),
                ));
            }
            m.insert(name.clone(), None);
            EVER.lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(name.clone());
        }
        let n = name.clone();
        let task = tokio::spawn(async move {
            let r = crate::engine::create_container(Some(&n), body).await;
            match &r {
                Ok(c) => {
                    if let Some(slot) = live().get_mut(&n) {
                        *slot = Some(c.id.clone());
                    }
                }
                Err(_) => {
                    live().remove(&n);
                    // A create that failed client-side (a timeout under load) may still
                    // have succeeded in the daemon, leaving a `Created` container: remove it
                    // by name now (404 when there is none). One the daemon finishes later
                    // is caught by the exit sweep (`shutdown_all`), which knows the name.
                    if let Ok(d) = super::connect_existing() {
                        if let Err(e) = super::remove_unregistered(&d, &n).await {
                            tracing::debug!("Could not remove {n} after its failed create: {e}");
                        }
                    }
                }
            }
            r
        });
        match task.await {
            Ok(Ok(c)) => Ok(c.id),
            Ok(Err(e)) => Err(LocalError::Docker(format!(
                "Container creation failed: {e}, check template for potential issue"
            ))),
            Err(e) => {
                live().remove(&name);
                Err(LocalError::Docker(format!(
                    "Container creation failed: {e}"
                )))
            }
        }
    }

    /// Drop a removed container (by id or name).
    pub fn forget(id_or_name: &str) {
        live().retain(|n, id| n != id_or_name && id.as_deref() != Some(id_or_name));
    }

    pub fn is_empty() -> bool {
        live().is_empty()
    }

    /// Names of every registered container.
    pub fn names() -> Vec<String> {
        live().keys().cloned().collect()
    }

    /// Wait until no create request is in flight (or `limit` passes).
    pub async fn wait_for_creates(limit: Duration) {
        let start = std::time::Instant::now();
        while live().values().any(Option::is_none) && start.elapsed() < limit {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}
