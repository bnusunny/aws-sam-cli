//! Docker side of `sam local`: the RIE overlay ("rapid") image, Lambda containers and the RIE
//! invoke call, over `bollard`.
//!
//! Ports `samcli/local/docker/{lambda_image.py, container.py, lambda_container.py}`.
//! Ports are always published on a loopback interface (see [`check_loopback`]).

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

use crate::providers::LayerVersion;
use crate::runtime;
use crate::LocalError;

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

/// Find and verify the RIE binary for `architecture`.
///
/// Lookup: `dir` (the caller's option), then `$SAM_RS_RIE_DIR`; a file found there must match
/// the pinned SHA-256. Otherwise, with the `bundled-rie` feature, the embedded copy is
/// extracted to `<app dir>/rapid/<sha256>/` (see [`extract_rie`]).
pub fn find_rie(dir: Option<&Path>, architecture: &str) -> Result<PathBuf, LocalError> {
    let env_dir = std::env::var_os("SAM_RS_RIE_DIR").map(PathBuf::from);
    let cache = crate::layers::app_dir().map(|a| a.join("rapid"));
    find_rie_in(dir, env_dir.as_deref(), cache.as_deref(), architecture)
}

fn find_rie_in(
    dir: Option<&Path>,
    env_dir: Option<&Path>,
    cache_root: Option<&Path>,
    architecture: &str,
) -> Result<PathBuf, LocalError> {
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
            let bytes = std::fs::read(c)?;
            let got = hex_sha256(&bytes);
            if got != expected {
                return Err(LocalError::User(format!(
                    "RIE binary {} has sha256 {got}, expected {expected} (upstream aws-sam-cli 1.174.1)",
                    c.display()
                )));
            }
            return Ok(c.clone());
        }
    }
    if let Some(bytes) = embedded_rie(architecture) {
        let root = cache_root.ok_or_else(|| {
            LocalError::User(
                "Cannot extract the bundled Lambda RIE: neither __SAM_CLI_APP_DIR nor HOME is set"
                    .into(),
            )
        })?;
        return extract_rie(root, &name, expected, bytes);
    }
    Err(LocalError::User(format!(
        "Lambda RIE binary {name} not found. Set SAM_RS_RIE_DIR to a directory holding upstream's samcli/local/rapid binaries. Looked in: {:?}",
        candidates
    )))
}

/// Write `bytes` (whose SHA-256 is `expected`) to `<root>/<expected>/<name>` unless a verified
/// copy is already there, and return that path.
///
/// The path is content-addressed, so different RIE versions never collide. A copy is reused
/// only when it is a regular file owned by this user with the right size and hash; a stale or
/// corrupt one is rewritten. The write goes to a temp file in the same directory (fsync, mode
/// 0755) and is renamed into place, so concurrent processes only ever see a whole file; the
/// last rename wins with identical bytes. Symlinks, non-files, entries owned by another user
/// and world-writable directories on the path are refused, not followed or replaced.
/// shortcut: the file is re-read for the image build after this check, so a same-user process
/// could still swap it in between; the build context then carries its bytes.
fn extract_rie(
    root: &Path,
    name: &str,
    expected: &str,
    bytes: &[u8],
) -> Result<PathBuf, LocalError> {
    let dir = root.join(expected);
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o755);
    b.create(&dir)?;
    for d in [root, dir.as_path()] {
        let m = std::fs::symlink_metadata(d)?;
        check_cache_entry(d, &m, true)?;
    }
    let path = dir.join(name);
    match std::fs::symlink_metadata(&path) {
        Ok(m) => {
            check_cache_entry(&path, &m, false)?;
            if m.len() == bytes.len() as u64 && hex_sha256(&std::fs::read(&path)?) == expected {
                return Ok(path);
            }
            tracing::debug!("rewriting {}: size or sha256 mismatch", path.display());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let mut tmp = tempfile::Builder::new()
        .prefix(".aws-lambda-rie-")
        .tempfile_in(&dir)?;
    tmp.write_all(bytes)?;
    #[cfg(unix)]
    tmp.as_file()
        .set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    tmp.as_file().sync_all()?;
    tmp.persist(&path).map_err(|e| e.error)?;
    std::fs::File::open(&dir)?.sync_all()?;
    Ok(path)
}

/// Refuse a cache entry that is a symlink, of the wrong kind, owned by another user, or (for a
/// directory) writable by everyone.
fn check_cache_entry(path: &Path, m: &std::fs::Metadata, dir: bool) -> Result<(), LocalError> {
    let refuse = |why: &str| {
        Err(LocalError::User(format!(
            "Refusing to use the Lambda RIE cache entry {}: {why}",
            path.display()
        )))
    };
    if m.file_type().is_symlink() {
        return refuse("it is a symlink");
    }
    if dir && !m.is_dir() || !dir && !m.is_file() {
        return refuse(if dir {
            "not a directory"
        } else {
            "not a regular file"
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if let Some(why) = foreign_entry(m.uid(), m.mode(), dir, current_euid()) {
            return refuse(&why);
        }
    }
    Ok(())
}

#[cfg(unix)]
fn foreign_entry(uid: u32, mode: u32, dir: bool, euid: u32) -> Option<String> {
    if uid != euid {
        return Some(format!("owned by uid {uid}, not {euid}"));
    }
    if dir && mode & 0o002 != 0 {
        return Some("world-writable directory".into());
    }
    None
}

#[cfg(unix)]
fn current_euid() -> u32 {
    rustix::process::geteuid().as_raw()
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
    let (base, mut rapid, runtime_tag) = if req.packagetype == crate::providers::IMAGE {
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
    if !req.layers.is_empty() && req.packagetype == crate::providers::ZIP {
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
    rie: &Path,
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
    b.append_path_with_name(rie, rie_name)?;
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
#[derive(Debug, Clone, Default)]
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

pub async fn remove(docker: &Docker, id: &str) -> Result<(), LocalError> {
    let r = remove_unregistered(docker, id).await;
    if r.is_ok() {
        registry::forget(id);
    }
    r
}

async fn remove_unregistered(docker: &Docker, id: &str) -> Result<(), LocalError> {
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
        Ok(()) => Ok(()),
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => Ok(()),
        Err(e) if e.to_string().contains("is already in progress") => Ok(()),
        Err(e) => Err(LocalError::Docker(e.to_string())),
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

    // RIE extraction (`extract_rie`) on small stand-in bytes and their own hash.
    const FAKE: &[u8] = b"fake rie bytes";

    fn fake_hash() -> String {
        hex_sha256(FAKE)
    }

    fn extract(root: &Path) -> Result<PathBuf, LocalError> {
        extract_rie(root, "aws-lambda-rie-x86_64", &fake_hash(), FAKE)
    }

    #[test]
    fn extract_fresh_writes_content_addressed_0755_file() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("rapid");
        let p = extract(&root).unwrap();
        assert_eq!(p, root.join(fake_hash()).join("aws-lambda-rie-x86_64"));
        assert_eq!(std::fs::read(&p).unwrap(), FAKE);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&p).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }
        // Only the binary is left in the directory (no temp files).
        assert_eq!(std::fs::read_dir(p.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn extract_reuses_a_verified_copy() {
        let d = tempfile::tempdir().unwrap();
        let p = extract(d.path()).unwrap();
        let before = std::fs::metadata(&p).unwrap();
        let again = extract(d.path()).unwrap();
        assert_eq!(again, p);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let after = std::fs::metadata(&p).unwrap();
            assert_eq!(
                after.ino(),
                before.ino(),
                "a verified copy is not rewritten"
            );
        }
        let _ = before;
    }

    #[test]
    fn extract_rewrites_a_corrupt_copy() {
        let d = tempfile::tempdir().unwrap();
        let p = extract(d.path()).unwrap();
        // Same size, other bytes: only the hash catches it.
        std::fs::write(&p, b"FAKE RIE BYTES").unwrap();
        assert_eq!(extract(d.path()).unwrap(), p);
        assert_eq!(std::fs::read(&p).unwrap(), FAKE);
        // Truncated.
        std::fs::write(&p, b"x").unwrap();
        extract(d.path()).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), FAKE);
    }

    #[test]
    fn extract_is_safe_under_concurrency() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().to_path_buf();
        let threads: Vec<_> = (0..16)
            .map(|_| {
                let root = root.clone();
                std::thread::spawn(move || extract(&root).unwrap())
            })
            .collect();
        let paths: Vec<PathBuf> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert!(paths.windows(2).all(|w| w[0] == w[1]));
        assert_eq!(std::fs::read(&paths[0]).unwrap(), FAKE);
        assert_eq!(
            std::fs::read_dir(paths[0].parent().unwrap())
                .unwrap()
                .count(),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn extract_refuses_symlinks() {
        let d = tempfile::tempdir().unwrap();
        let elsewhere = d.path().join("elsewhere");
        std::fs::write(&elsewhere, FAKE).unwrap();
        // The binary itself is a symlink (even to the right bytes).
        let root = d.path().join("a");
        let dir = root.join(fake_hash());
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.join("aws-lambda-rie-x86_64")).unwrap();
        let e = extract(&root).unwrap_err();
        assert!(e.to_string().contains("symlink"), "{e}");
        // The content-addressed directory is a symlink.
        let root = d.path().join("b");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir(d.path().join("target")).unwrap();
        std::os::unix::fs::symlink(d.path().join("target"), root.join(fake_hash())).unwrap();
        let e = extract(&root).unwrap_err();
        assert!(e.to_string().contains("symlink"), "{e}");
        // The cache root is a symlink.
        let root = d.path().join("c");
        std::os::unix::fs::symlink(d.path().join("target"), &root).unwrap();
        let e = extract(&root).unwrap_err();
        assert!(e.to_string().contains("symlink"), "{e}");
        assert_eq!(std::fs::read(&elsewhere).unwrap(), FAKE);
    }

    #[test]
    fn extract_refuses_a_non_file() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join(fake_hash()).join("aws-lambda-rie-x86_64")).unwrap();
        let e = extract(d.path()).unwrap_err();
        assert!(e.to_string().contains("not a regular file"), "{e}");
    }

    #[cfg(unix)]
    #[test]
    fn foreign_owner_and_world_writable_are_refused() {
        assert_eq!(foreign_entry(1000, 0o100755, false, 1000), None);
        assert_eq!(foreign_entry(1000, 0o40775, true, 1000), None);
        assert!(foreign_entry(0, 0o100755, false, 1000)
            .unwrap()
            .contains("owned by uid 0"));
        assert!(foreign_entry(1000, 0o41777, true, 1000)
            .unwrap()
            .contains("world-writable"));
        // A world-writable mode on the file itself is caught by the hash check, not here.
        assert_eq!(foreign_entry(1000, 0o100777, false, 1000), None);
    }

    #[cfg(unix)]
    #[test]
    fn extract_refuses_world_writable_dir() {
        use std::os::unix::fs::PermissionsExt as _;
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join(fake_hash());
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let e = extract(d.path()).unwrap_err();
        assert!(e.to_string().contains("world-writable"), "{e}");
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

    #[cfg(feature = "bundled-rie")]
    #[test]
    fn lookup_order_caller_dir_then_env_dir_then_embedded() {
        let x86 = embedded_rie("x86_64").unwrap();
        let name = "aws-lambda-rie-x86_64";
        let d = tempfile::tempdir().unwrap();
        let (caller, env, cache) = (d.path().join("c"), d.path().join("e"), d.path().join("r"));
        for p in [&caller, &env] {
            std::fs::create_dir_all(p).unwrap();
            std::fs::write(p.join(name), x86).unwrap();
        }
        let find = |c: Option<&Path>, e: Option<&Path>| find_rie_in(c, e, Some(&cache), "x86_64");
        assert_eq!(find(Some(&caller), Some(&env)).unwrap(), caller.join(name));
        assert_eq!(find(None, Some(&env)).unwrap(), env.join(name));
        // A directory without the file falls through to the next source.
        let empty = d.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        assert_eq!(find(Some(&empty), Some(&env)).unwrap(), env.join(name));
        assert!(
            !cache.exists(),
            "the embedded copy is not extracted while an override works"
        );
        let got = find(Some(&empty), None).unwrap();
        assert_eq!(got, cache.join(RIE_SHA256[0].1).join(name));
        assert_eq!(hex_sha256(&std::fs::read(&got).unwrap()), RIE_SHA256[0].1);
        // The env override is still hash-checked, and never falls back to the embedded copy.
        std::fs::write(env.join(name), b"tampered").unwrap();
        let e = find(None, Some(&env)).unwrap_err();
        assert!(e.to_string().contains("expected 5ccd1df1"), "{e}");
        // arm64 comes from its own embedded binary.
        let arm = find_rie_in(None, None, Some(&cache), "arm64").unwrap();
        assert_eq!(hex_sha256(&std::fs::read(&arm).unwrap()), RIE_SHA256[1].1);
        // No app dir to extract into.
        let e = find_rie_in(None, None, None, "x86_64").unwrap_err();
        assert!(e.to_string().contains("HOME"), "{e}");
    }

    #[cfg(not(feature = "bundled-rie"))]
    #[test]
    fn without_bundled_rie_the_error_is_unchanged() {
        let d = tempfile::tempdir().unwrap();
        let e = find_rie_in(Some(d.path()), None, Some(d.path()), "x86_64").unwrap_err();
        assert!(
            e.to_string().starts_with(
                "Lambda RIE binary aws-lambda-rie-x86_64 not found. Set SAM_RS_RIE_DIR to a directory holding upstream's samcli/local/rapid binaries. Looked in: "
            ),
            "{e}"
        );
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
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
pub async fn shutdown_all() {
    registry::close();
    cleanup_all().await;
}

/// Every container [`LambdaContainer::create`] makes: its name (chosen before the create
/// request, so an interrupted create can still be found) and, once known, its id.
pub mod registry {
    use std::collections::HashMap;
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

    pub fn close() {
        CLOSED.store(true, Ordering::SeqCst);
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
        }
        let n = name.clone();
        let task = tokio::spawn(async move {
            let r = crate::engine::create_container(Some(&n), body).await;
            let mut m = live();
            match &r {
                Ok(c) => {
                    if let Some(slot) = m.get_mut(&n) {
                        *slot = Some(c.id.clone());
                    }
                }
                // Not created: nothing to remove.
                Err(_) => {
                    m.remove(&n);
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
