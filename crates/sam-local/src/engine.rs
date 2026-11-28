//! Container runtime selection: Docker or Finch.
//!
//! Upstream: `samcli/local/docker/container_client_factory.py` (`ContainerClientFactory`),
//! `platform_config.py` (per-OS Finch socket, administrator preference, messages),
//! `container_engine.py` and the socket parts of `container_client.py`
//! (`DockerContainerClient` / `FinchContainerClient`).
//!
//! Finch speaks the Docker Engine API through finch-daemon, so both runtimes are driven with
//! the same bollard client; only the socket and a few runtime-specific behaviours differ
//! ([`Engine`]).
//!
//! Selection (`ContainerClientFactory.create_client`):
//! 1. an administrator preference (macOS `/Library/Preferences/com.amazon.samcli.plist`,
//!    `DefaultContainerRuntime`; none on Linux and Windows) enforces that runtime, or fails
//!    with `ContainerEnforcementException`;
//! 2. otherwise Docker (`DOCKER_HOST`, else the default socket), then Finch;
//! 3. neither answering a ping is `ContainerNotReachableException`.
//!
//! Test seams (both sides of the M2 harness honour them; `sam_oracle.py` patches upstream's
//! platform handler the same way): [`FINCH_SOCKET_ENV`] replaces the platform's Finch socket
//! and [`ADMIN_PREFERENCE_ENV`] the value read from the administrator config (only where no
//! administrator plist exists).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use bollard::Docker;

use crate::LocalError;

/// Replaces the platform's Finch socket URL (`unix://...`) where Finch is supported.
pub const FINCH_SOCKET_ENV: &str = "__SAM_RS_FINCH_SOCKET";
/// Replaces the administrator config's `DefaultContainerRuntime` value.
pub const ADMIN_PREFERENCE_ENV: &str = "__SAM_RS_ADMIN_CONTAINER_PREFERENCE";

/// bollard's default socket (`connect_with_local_defaults` without a `unix://` DOCKER_HOST).
const DEFAULT_DOCKER_SOCKET: &str = "unix:///var/run/docker.sock";
const MACOS_ADMIN_PLIST: &str = "/Library/Preferences/com.amazon.samcli.plist";

const GENERIC_MESSAGE: &str = "Running AWS SAM projects locally requires a container runtime. Do you have Docker or Finch installed and running?";

/// `ContainerEngine`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    Docker,
    Finch,
}

impl Engine {
    /// `get_runtime_type()`.
    pub fn as_str(self) -> &'static str {
        match self {
            Engine::Docker => "docker",
            Engine::Finch => "finch",
        }
    }

    /// `is_dockerfile_error`: the daemon's wording for a missing Dockerfile (a 5xx).
    pub fn is_dockerfile_error(self, message: &str) -> bool {
        match self {
            Engine::Docker => [
                "Cannot locate specified Dockerfile",
                "failed to read dockerfile",
            ]
            .iter()
            .any(|p| message.contains(p)),
            Engine::Finch => message.to_lowercase().contains("no such file or directory"),
        }
    }

    /// `_describe_pull_failure`: Finch adds sign-in guidance to a pull that failed in a way
    /// that points at registry credentials; Docker keeps the error as is.
    pub fn describe_pull_failure(self, error: &str) -> String {
        if self == Engine::Docker || !is_registry_auth_failure(error) {
            return error.to_owned();
        }
        let host = Host::current();
        let credentials = match host.finch_registry_config() {
            Some(p) if host.uses_finch_registry_config() => p,
            _ => docker_config_file(),
        };
        format!(
            "{error}\nIf the registry requires sign-in or limits anonymous pulls, run `finch login <registry>` (on Linux, without sudo) and make sure {} is readable by your user.",
            credentials.display()
        )
    }
}

/// `REGISTRY_AUTH_FAILURE_PATTERN`: `\b(?:401|403|404|429)\b|unauthorized|denied|not found|
/// toomanyrequests|rate limit`, case-insensitive.
fn is_registry_auth_failure(error: &str) -> bool {
    let re = regex::Regex::new(
        r"(?i)\b(?:401|403|404|429)\b|unauthorized|denied|not found|toomanyrequests|rate limit",
    )
    .expect("static pattern");
    re.is_match(error)
}

/// `platform.system()` as far as `_PLATFORM_HANDLERS` tells them apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    MacOs,
    Linux,
    Windows,
    /// No platform handler: no Finch, no administrator preference.
    Other,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Platform::MacOs
        } else if cfg!(target_os = "linux") {
            Platform::Linux
        } else if cfg!(windows) {
            Platform::Windows
        } else {
            Platform::Other
        }
    }

    /// `PlatformHandler.get_finch_socket_path` (None where `supports_finch` is false).
    fn finch_socket(self) -> Option<&'static str> {
        match self {
            Platform::MacOs => Some("unix:////Applications/Finch/lima/data/finch/sock/finch.sock"),
            Platform::Linux => Some("unix:///var/run/finch.sock"),
            Platform::Windows | Platform::Other => None,
        }
    }
}

/// What selection reads from the machine. [`Host::current`] in production; tests build one.
#[derive(Debug, Clone, Default)]
pub struct Host {
    pub platform: Option<Platform>,
    /// `DOCKER_HOST`.
    pub docker_host: Option<String>,
    /// [`FINCH_SOCKET_ENV`].
    pub finch_socket: Option<String>,
    /// The administrator config's raw value (before `read_config` normalises it).
    pub admin_config: Option<String>,
    /// `$DOCKER_CONFIG`.
    pub docker_config: Option<String>,
    pub home: Option<PathBuf>,
}

/// `ContainerEnforcementException` (`enforced`) or `ContainerNotReachableException`: both
/// `UserException`s whose text is the platform's message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeError {
    pub enforced: bool,
    pub message: String,
}

impl RuntimeError {
    /// The exception's class name (`failure_result_json`'s `error.type`).
    pub fn exception_type(&self) -> &'static str {
        if self.enforced {
            "ContainerEnforcementException"
        } else {
            "ContainerNotReachableException"
        }
    }
}

impl std::fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// The runtime picked by [`Host::select`] and its socket URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selected {
    pub engine: Engine,
    /// `get_socket_path()`: Docker's is `DOCKER_HOST` ("" when unset), Finch's the platform's.
    pub socket_path: String,
}

impl Host {
    pub fn current() -> Self {
        let platform = Platform::current();
        let env = |k: &str| std::env::var(k).ok();
        let admin_config = admin_config(
            platform,
            std::env::var(ADMIN_PREFERENCE_ENV).ok(),
            Path::new(MACOS_ADMIN_PLIST),
        );
        Host {
            platform: Some(platform),
            docker_host: env("DOCKER_HOST"),
            finch_socket: env(FINCH_SOCKET_ENV),
            admin_config,
            docker_config: env("DOCKER_CONFIG").filter(|v| !v.is_empty()),
            home: env("HOME").map(PathBuf::from),
        }
    }

    fn platform(&self) -> Platform {
        self.platform.unwrap_or(Platform::Other)
    }

    /// `get_finch_socket_path()`.
    pub fn finch_socket_path(&self) -> Option<String> {
        let default = self.platform().finch_socket()?;
        Some(
            self.finch_socket
                .clone()
                .unwrap_or_else(|| default.to_owned()),
        )
    }

    /// `PlatformHandler.read_config`: lower-cased and stripped, None when unset or empty.
    /// Windows has no administrator config (upstream's reader is a placeholder).
    fn read_config(&self) -> Option<String> {
        match self.platform() {
            Platform::Other | Platform::Windows => None,
            _ => self
                .admin_config
                .as_deref()
                .filter(|v| !v.is_empty())
                .map(|v| v.to_lowercase().trim().to_owned()),
        }
    }

    /// `get_admin_container_preference` with `_get_validate_admin_container_preference`'s logs.
    pub fn admin_preference(&self) -> Option<Engine> {
        let pref = self.read_config().filter(|p| !p.is_empty())?;
        tracing::info!("Administrator container preference detected.");
        let engine = match pref.as_str() {
            "docker" => Engine::Docker,
            "finch" => Engine::Finch,
            _ => {
                tracing::info!("Invalid administrator container preference: {pref}.");
                return None;
            }
        };
        let mut shown = pref.clone();
        shown[..1].make_ascii_uppercase();
        tracing::info!("Valid administrator container preference: {shown}.");
        Some(engine)
    }

    /// `PlatformHandler.get_container_not_reachable_message` (`_get_error_message`).
    pub fn not_reachable_message(&self) -> String {
        match self.platform() {
            Platform::Windows => "Running AWS SAM projects locally requires a container runtime. Do you have Docker installed and running?".into(),
            Platform::Other => GENERIC_MESSAGE.into(),
            Platform::MacOs | Platform::Linux => match self.read_config().as_deref() {
                Some("finch") => "Running AWS SAM projects locally requires Finch. Do you have Finch installed and running?".into(),
                Some("docker") => "Running AWS SAM projects locally requires Docker. Do you have Docker installed and running?".into(),
                _ => GENERIC_MESSAGE.into(),
            },
        }
    }

    /// `DockerContainerClient()`: None when `DOCKER_HOST` names the Finch socket
    /// (`ContainerInvalidSocketPathException`, swallowed by `_try_create_docker_client`).
    fn docker_socket(&self) -> Option<String> {
        let env = self.docker_host.clone().unwrap_or_default();
        if !env.is_empty() && Some(&env) == self.finch_socket_path().as_ref() {
            tracing::debug!(
                "Failed to create Docker client: DOCKER_HOST is set to Finch socket path {env}! Abort creating Docker client."
            );
            return None;
        }
        Some(env)
    }

    /// The URL the Docker client talks to: what bollard's `connect_with_local_defaults` uses.
    ///
    /// shortcut: only a `unix://` DOCKER_HOST is used (tcp/ssh hosts fall back to the default
    /// socket, as bollard's local defaults do); upgrade together with the bollard connect.
    /// So with a `tcp://` DOCKER_HOST and no default socket, sam-rs selects Finch (when it
    /// answers) where upstream would use the tcp Docker daemon (review r11 m7).
    fn docker_url(socket: &str) -> String {
        if socket.starts_with("unix://") {
            socket.to_owned()
        } else {
            DEFAULT_DOCKER_SOCKET.to_owned()
        }
    }

    fn try_docker(&self, ping: &dyn Fn(&str) -> bool) -> Option<Selected> {
        let socket = self.docker_socket()?;
        ping(&Self::docker_url(&socket)).then_some(Selected {
            engine: Engine::Docker,
            socket_path: socket,
        })
    }

    fn try_finch(&self, ping: &dyn Fn(&str) -> bool) -> Option<Selected> {
        let Some(socket) = self.finch_socket_path() else {
            tracing::debug!(
                "Failed to create Finch client: Finch is not supported on current platform!"
            );
            return None;
        };
        ping(&socket).then_some(Selected {
            engine: Engine::Finch,
            socket_path: socket,
        })
    }

    /// `ContainerClientFactory.create_client` without the client.
    pub fn select(&self, ping: &dyn Fn(&str) -> bool) -> Result<Selected, RuntimeError> {
        let fail = |enforced| RuntimeError {
            enforced,
            message: self.not_reachable_message(),
        };
        match self.admin_preference() {
            Some(Engine::Docker) => {
                let s = self.try_docker(ping).ok_or_else(|| fail(true))?;
                tracing::debug!("Using Docker as Container Engine (enforced).");
                Ok(s)
            }
            Some(Engine::Finch) => {
                let s = self.try_finch(ping).ok_or_else(|| fail(true))?;
                tracing::debug!("Using Finch as Container Engine (enforced).");
                Ok(s)
            }
            None => {
                if let Some(s) = self.try_docker(ping) {
                    tracing::debug!("Using Docker as Container Engine.");
                    return Ok(s);
                }
                tracing::debug!("Docker client not created, trying creating Finch client.");
                if let Some(s) = self.try_finch(ping) {
                    tracing::debug!("Using Finch as Container Engine.");
                    return Ok(s);
                }
                tracing::debug!("No container runtime available");
                Err(fail(false))
            }
        }
    }

    /// `get_finch_registry_config_path`: macOS only (`$DOCKER_CONFIG` or `~/.finch`).
    fn finch_registry_config(&self) -> Option<PathBuf> {
        if self.platform() != Platform::MacOs {
            return None;
        }
        let dir = match &self.docker_config {
            Some(d) => PathBuf::from(d),
            None => self.home.clone()?.join(".finch"),
        };
        Some(dir.join("config.json"))
    }

    /// `_uses_finch_registry_config`: the Finch config exists and is a JSON object.
    ///
    /// shortcut: sam-rs sends no registry credentials from any config file (pulls are
    /// anonymous), so only the warnings that depend on which file upstream would use are
    /// ported; credential-helper checks are not.
    fn uses_finch_registry_config(&self) -> bool {
        self.finch_registry_config()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .is_some_and(|v| v.is_object())
    }

    /// `FinchContainerClient.warn_about_registry_credentials`: the Docker client config
    /// exists but the user cannot read it (a `finch login` run as root).
    pub fn registry_credentials_warning(&self) -> Option<String> {
        if self.uses_finch_registry_config() {
            return None;
        }
        let dir = self.docker_config_dir();
        if docker_config_readable(&dir) {
            return None;
        }
        Some(format!(
            "The registry credentials in {} cannot be read by the current user, so images are pulled without credentials and may be rate limited. This happens when `finch login` runs as root before that file exists. Run `finch login` without sudo, or give the file back to your user (sudo chown -R $USER {}).",
            dir.join("config.json").display(),
            dir.display()
        ))
    }

    fn docker_config_dir(&self) -> PathBuf {
        match &self.docker_config {
            Some(d) => PathBuf::from(d),
            None => self.home.clone().unwrap_or_default().join(".docker"),
        }
    }
}

fn docker_config_file() -> PathBuf {
    Host::current().docker_config_dir().join("config.json")
}

/// `_is_docker_config_readable`: a missing config is readable.
fn docker_config_readable(dir: &Path) -> bool {
    if !dir.is_dir() {
        return true;
    }
    if std::fs::read_dir(dir).is_err() {
        return false;
    }
    let file = dir.join("config.json");
    !file.is_file() || std::fs::File::open(&file).is_ok()
}

/// The administrator config's raw value. The [`ADMIN_PREFERENCE_ENV`] test seam applies only
/// where no administrator plist exists: an administrator's macOS policy is never overridden
/// from the environment (review r11 m1).
fn admin_config(platform: Platform, seam: Option<String>, plist: &Path) -> Option<String> {
    if platform == Platform::MacOs && plist.exists() {
        return read_macos_plist(plist);
    }
    seam
}

/// `MacOSHandler._read_config`: `DefaultContainerRuntime` from the plist, binary or XML,
/// through `plutil` (shipped with macOS) so no plist parser is needed.
fn read_macos_plist(path: &Path) -> Option<String> {
    if !path.exists() {
        tracing::debug!(
            "Administrator config file not found on macOS: {}.",
            path.display()
        );
        return None;
    }
    let out = std::process::Command::new("/usr/bin/plutil")
        .args(["-convert", "xml1", "-o", "-"])
        .arg(path)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success());
    let Some(out) = out else {
        tracing::debug!("Error reading macOS administrator config: plutil failed.");
        return None;
    };
    plist_string(
        &String::from_utf8_lossy(&out.stdout),
        "DefaultContainerRuntime",
    )
}

/// The value of `<key>{key}</key>` in an XML plist (`str(...)` of a string, integer or bool).
fn plist_string(xml: &str, key: &str) -> Option<String> {
    let re = regex::Regex::new(&format!(
        r"<key>{}</key>\s*(?:<(string|integer|real)>([^<]*)</(?:string|integer|real)>|<(true|false)\s*/>|<string\s*/>)",
        regex::escape(key)
    ))
    .ok()?;
    let c = re.captures(xml)?;
    if let Some(b) = c.get(3) {
        return Some(
            if b.as_str() == "true" {
                "True"
            } else {
                "False"
            }
            .into(),
        );
    }
    let v = c.get(2).map_or("", |m| m.as_str());
    Some(
        v.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&"),
    )
}

/// `client.ping()`: `GET /_ping` answered with 200 on a `unix://` socket.
///
/// Sync, so selection works from sync and async callers alike.
pub fn ping(url: &str) -> bool {
    let Some(path) = url.strip_prefix("unix://") else {
        return false;
    };
    let Ok(mut s) = std::os::unix::net::UnixStream::connect(path) else {
        return false;
    };
    let timeout = Some(Duration::from_secs(10));
    let _ = s.set_read_timeout(timeout);
    let _ = s.set_write_timeout(timeout);
    if s.write_all(b"GET /_ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return false;
    }
    let mut head = Vec::new();
    let mut buf = [0u8; 64];
    while !head.contains(&b'\n') && head.len() < 256 {
        match s.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => head.extend_from_slice(&buf[..n]),
        }
    }
    let line = String::from_utf8_lossy(&head);
    let mut parts = line.split_whitespace();
    parts.next().is_some_and(|v| v.starts_with("HTTP/1.")) && parts.next() == Some("200")
}

/// `get_validated_container_client()`: the selected runtime's client.
#[derive(Debug, Clone)]
pub struct ContainerClient {
    pub docker: Docker,
    pub engine: Engine,
    pub socket_path: String,
}

/// `get_validated_container_client()` as a [`LocalError::User`].
pub fn create_client() -> Result<ContainerClient, LocalError> {
    create().map_err(|e| LocalError::User(e.message))
}

/// The runtime this process selected. Selected once per process (a failed selection is
/// retried); the registry-credentials warning appears once, as upstream's `_warn_once`.
/// Upstream's `create_client` re-reads the administrator preference on every call, and each
/// `get_validated_container_client()` site (`ContainerManager`, the image observer,
/// `LambdaImage`, each `Container`, `BuildContext.set_up`, `ApplicationBuilder`) calls it
/// again, so its INFO lines repeat: [`create`] and [`replay_admin_logs`] replay them.
static SELECTED: std::sync::OnceLock<Selected> = std::sync::OnceLock::new();

/// Upstream's `get_validated_container_client()` where sam-rs reuses the client it has: the
/// administrator-preference INFO lines that call logs (nothing without a preference, or
/// before a runtime was selected).
pub fn replay_admin_logs() {
    if SELECTED.get().is_some() {
        let _ = Host::current().admin_preference();
    }
}

/// `ContainerClientFactory.create_client`.
pub fn create() -> Result<ContainerClient, RuntimeError> {
    client(true)
}

/// The selected runtime's client without upstream's per-call logs, for sam-rs's own
/// bookkeeping where upstream creates no client (removing containers on exit).
pub fn existing_client() -> Result<ContainerClient, RuntimeError> {
    client(false)
}

fn client(replay: bool) -> Result<ContainerClient, RuntimeError> {
    let host = Host::current();
    let selected = match SELECTED.get() {
        Some(s) => {
            if replay {
                let _ = host.admin_preference();
            }
            s.clone()
        }
        None => {
            let s = host.select(&ping)?;
            if s.engine == Engine::Finch {
                if let Some(w) = host.registry_credentials_warning() {
                    tracing::warn!("{w}");
                }
            }
            SELECTED.get_or_init(|| s).clone()
        }
    };
    let docker = match selected.engine {
        Engine::Docker => Docker::connect_with_local_defaults(),
        // `API_DEFAULT_VERSION` (1.49) never reaches the daemon: bollard's request paths are
        // unversioned (see `create_container_on`), so finch-daemon 0.23 (API 1.43) serves
        // them at its own version. Upstream's clients pin `DOCKER_MIN_API_VERSION` 1.35 with
        // a fallback ping; sam-rs negotiates nothing (shortcut: upgrade if bollard starts
        // sending the version, or a daemon needs one).
        Engine::Finch => {
            Docker::connect_with_unix(&selected.socket_path, 120, bollard::API_DEFAULT_VERSION)
        }
    }
    .map_err(|e| {
        tracing::debug!("Failed to create {} client: {e}", selected.engine.as_str());
        RuntimeError {
            enforced: false,
            message: host.not_reachable_message(),
        }
    })?;
    Ok(ContainerClient {
        docker,
        engine: selected.engine,
        socket_path: selected.socket_path,
    })
}

/// The unix socket path the container-create request goes to: the selected runtime's, or,
/// before any selection (sam-local's own Docker tests), where bollard's local defaults connect.
fn create_socket_path() -> String {
    let url = match SELECTED.get() {
        Some(s) if s.engine == Engine::Finch => s.socket_path.clone(),
        Some(s) => Host::docker_url(&s.socket_path),
        None => Host::docker_url(&std::env::var("DOCKER_HOST").unwrap_or_default()),
    };
    url.strip_prefix("unix://").unwrap_or(&url).to_owned()
}

/// bollard's client timeout (`DEFAULT_TIMEOUT`), kept for the create request sent here.
const CREATE_TIMEOUT: Duration = Duration::from_secs(120);

/// `POST /containers/create` on the selected runtime, Docker or Finch alike.
///
/// finch-daemon (0.23) answers without the `Warnings` field, which bollard's
/// `ContainerCreateResponse` requires: the container exists but bollard reports a JSON error
/// and the id is lost (the container leaks). The reply shape depends on the daemon, not on
/// the selected engine: a `DOCKER_HOST` that names finch-daemon under another spelling
/// (`unix:///run/finch.sock` on Linux, a 3-slash macOS Lima path) selects Docker on both
/// sides, as upstream compares the socket as a string, and docker-py reads only `Id`. So the
/// request is always sent here, and only `Id` (and `Warnings` if present) is read.
pub async fn create_container(
    name: Option<&str>,
    body: bollard::models::ContainerCreateBody,
) -> Result<bollard::models::ContainerCreateResponse, bollard::errors::Error> {
    create_container_on(&create_socket_path(), name, body).await
}

async fn create_container_on(
    path: &str,
    name: Option<&str>,
    body: bollard::models::ContainerCreateBody,
) -> Result<bollard::models::ContainerCreateResponse, bollard::errors::Error> {
    let query = name.map_or_else(String::new, |n| format!("?name={}", query_escape(n)));
    let payload = serde_json::to_vec(&body).map_err(bollard::errors::Error::from)?;
    // Unversioned, as bollard's own requests really are: its `Uri::parse` builds
    // `/v1.49/<path>` and then `Url::join`s the absolute path, which drops the prefix. A
    // `/v1.49` path is refused by Docker 25 (API 1.44) and finch-daemon 0.23 (1.43).
    let target = format!("/containers/create{query}");
    let (status, reply) = tokio::time::timeout(CREATE_TIMEOUT, post_json(path, &target, &payload))
        .await
        .map_err(|_| bollard::errors::Error::RequestTimeoutError)?
        .map_err(bollard::errors::Error::from)?;
    create_reply(status, &reply)
}

/// A container-create reply: `Id` required, `Warnings` optional (absent on finch-daemon).
fn create_reply(
    status: u16,
    reply: &[u8],
) -> Result<bollard::models::ContainerCreateResponse, bollard::errors::Error> {
    let v: serde_json::Value = serde_json::from_slice(reply).unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err(bollard::errors::Error::DockerResponseServerError {
            status_code: status,
            message: v["message"].as_str().map_or_else(
                || String::from_utf8_lossy(reply).into_owned(),
                str::to_owned,
            ),
        });
    }
    let id = v["Id"].as_str().unwrap_or_default().to_owned();
    if id.is_empty() {
        return Err(bollard::errors::Error::DockerResponseServerError {
            status_code: status,
            message: format!(
                "container create answered without an Id: {}",
                String::from_utf8_lossy(reply)
            ),
        });
    }
    let warnings = v["Warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|w| w.as_str().map(str::to_owned))
        .collect();
    Ok(bollard::models::ContainerCreateResponse { id, warnings })
}

/// A query value, percent-encoded outside the unreserved set.
fn query_escape(v: &str) -> String {
    v.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// One `POST` with a JSON body over a unix socket (`Connection: close`): status and body.
async fn post_json(socket: &str, target: &str, body: &[u8]) -> std::io::Result<(u16, Vec<u8>)> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::UnixStream::connect(socket).await?;
    let head = format!(
        "POST {target} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).await?;
    s.write_all(body).await?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await?;
    parse_http_reply(&raw)
}

/// Status and (de-chunked) body of a whole HTTP/1.1 reply.
fn parse_http_reply(raw: &[u8]) -> std::io::Result<(u16, Vec<u8>)> {
    let bad = |m: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, m.to_owned());
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| bad("no HTTP header end"))?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| bad("no HTTP status"))?;
    let mut body = raw[split + 4..].to_vec();
    let chunked = head.lines().any(|l| {
        let l = l.to_ascii_lowercase();
        l.starts_with("transfer-encoding:") && l.contains("chunked")
    });
    if chunked {
        let mut out = Vec::new();
        let mut rest = &body[..];
        while let Some(eol) = rest.windows(2).position(|w| w == b"\r\n") {
            let size = usize::from_str_radix(String::from_utf8_lossy(&rest[..eol]).trim(), 16)
                .map_err(|_| bad("bad chunk size"))?;
            rest = &rest[eol + 2..];
            if size == 0 || rest.len() < size {
                break;
            }
            out.extend_from_slice(&rest[..size]);
            rest = rest.get(size + 2..).unwrap_or_default();
        }
        body = out;
    }
    Ok((status, body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn linux() -> Host {
        Host {
            platform: Some(Platform::Linux),
            ..Default::default()
        }
    }

    /// A ping that answers for the given URLs and records every URL it was asked about.
    fn pinger(up: &[&str]) -> (Vec<String>, RefCell<Vec<String>>) {
        (
            up.iter().map(|s| s.to_string()).collect(),
            RefCell::new(Vec::new()),
        )
    }

    fn run(host: &Host, up: &[&str]) -> (Result<Selected, String>, Vec<String>) {
        let (up, asked) = pinger(up);
        let r = host.select(&|u: &str| {
            asked.borrow_mut().push(u.to_owned());
            up.iter().any(|x| x == u)
        });
        (r.map_err(|e| e.message), asked.into_inner())
    }

    const GENERIC: &str = GENERIC_MESSAGE;

    #[test]
    fn auto_detect_prefers_docker_then_finch() {
        let h = linux();
        let (r, asked) = run(&h, &[DEFAULT_DOCKER_SOCKET, "unix:///var/run/finch.sock"]);
        assert_eq!(
            r.unwrap(),
            Selected {
                engine: Engine::Docker,
                socket_path: "".into()
            }
        );
        assert_eq!(asked, [DEFAULT_DOCKER_SOCKET]);

        let (r, asked) = run(&h, &["unix:///var/run/finch.sock"]);
        assert_eq!(
            r.unwrap(),
            Selected {
                engine: Engine::Finch,
                socket_path: "unix:///var/run/finch.sock".into()
            }
        );
        assert_eq!(asked, [DEFAULT_DOCKER_SOCKET, "unix:///var/run/finch.sock"]);

        let (r, _) = run(&h, &[]);
        assert_eq!(r.unwrap_err(), GENERIC);
    }

    #[test]
    fn docker_host_and_finch_override() {
        let h = Host {
            docker_host: Some("unix:///tmp/d.sock".into()),
            finch_socket: Some("unix:///tmp/f.sock".into()),
            ..linux()
        };
        let (r, asked) = run(&h, &["unix:///tmp/f.sock"]);
        assert_eq!(r.unwrap().engine, Engine::Finch);
        assert_eq!(asked, ["unix:///tmp/d.sock", "unix:///tmp/f.sock"]);
        // A non-unix DOCKER_HOST is probed where bollard connects: the default socket.
        let h = Host {
            docker_host: Some("tcp://127.0.0.1:2375".into()),
            ..linux()
        };
        let (r, _) = run(&h, &[DEFAULT_DOCKER_SOCKET]);
        assert_eq!(r.unwrap().socket_path, "tcp://127.0.0.1:2375");
    }

    #[test]
    fn docker_host_on_the_finch_socket_is_not_docker() {
        let h = Host {
            docker_host: Some("unix:///var/run/finch.sock".into()),
            ..linux()
        };
        let (r, asked) = run(&h, &["unix:///var/run/finch.sock"]);
        assert_eq!(r.unwrap().engine, Engine::Finch);
        assert_eq!(asked, ["unix:///var/run/finch.sock"]);
    }

    #[test]
    fn admin_preference_enforces_and_names_the_runtime() {
        let finch = Host {
            admin_config: Some(" FINCH ".into()),
            ..linux()
        };
        let (r, asked) = run(&finch, &[DEFAULT_DOCKER_SOCKET]);
        assert_eq!(
            r.unwrap_err(),
            "Running AWS SAM projects locally requires Finch. Do you have Finch installed and running?"
        );
        assert_eq!(asked, ["unix:///var/run/finch.sock"]);
        let (r, _) = run(&finch, &["unix:///var/run/finch.sock"]);
        assert_eq!(r.unwrap().engine, Engine::Finch);

        let docker = Host {
            admin_config: Some("Docker".into()),
            ..linux()
        };
        let (r, asked) = run(&docker, &["unix:///var/run/finch.sock"]);
        assert_eq!(
            r.unwrap_err(),
            "Running AWS SAM projects locally requires Docker. Do you have Docker installed and running?"
        );
        assert_eq!(asked, [DEFAULT_DOCKER_SOCKET]);

        // An unknown preference falls back to auto-detection and the generic message.
        let other = Host {
            admin_config: Some("podman".into()),
            ..linux()
        };
        let (r, asked) = run(&other, &[]);
        assert_eq!(r.unwrap_err(), GENERIC);
        assert_eq!(asked.len(), 2);
        let empty = Host {
            admin_config: Some("  ".into()),
            ..linux()
        };
        assert_eq!(empty.admin_preference(), None);
        assert_eq!(empty.not_reachable_message(), GENERIC);
    }

    #[test]
    fn error_kinds() {
        let finch = Host {
            admin_config: Some("finch".into()),
            ..linux()
        };
        let e = finch.select(&|_: &str| false).unwrap_err();
        assert_eq!(e.exception_type(), "ContainerEnforcementException");
        let e = linux().select(&|_: &str| false).unwrap_err();
        assert_eq!(e.exception_type(), "ContainerNotReachableException");
    }

    #[test]
    fn platforms() {
        let win = Host {
            platform: Some(Platform::Windows),
            ..Default::default()
        };
        let (r, asked) = run(&win, &["unix:///var/run/finch.sock"]);
        assert_eq!(
            r.unwrap_err(),
            "Running AWS SAM projects locally requires a container runtime. Do you have Docker installed and running?"
        );
        assert_eq!(asked, [DEFAULT_DOCKER_SOCKET]);
        // Windows reads no administrator config: auto-detection, Docker only.
        let win_finch = Host {
            admin_config: Some("finch".into()),
            ..win.clone()
        };
        assert_eq!(run(&win_finch, &[]).1, [DEFAULT_DOCKER_SOCKET]);
        let mac = Host {
            platform: Some(Platform::MacOs),
            ..Default::default()
        };
        assert_eq!(
            mac.finch_socket_path().unwrap(),
            "unix:////Applications/Finch/lima/data/finch/sock/finch.sock"
        );
        let other = Host {
            platform: None,
            admin_config: Some("finch".into()),
            ..Default::default()
        };
        assert_eq!(other.admin_preference(), None);
        assert_eq!(other.finch_socket_path(), None);
        // The override applies only where Finch is supported.
        let win_override = Host {
            finch_socket: Some("unix:///x".into()),
            ..win
        };
        assert_eq!(win_override.finch_socket_path(), None);
    }

    #[test]
    fn ping_talks_to_a_stand_in_socket() {
        use std::os::unix::net::UnixListener;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("finch.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let url = format!("unix://{}", path.display());
        let server = std::thread::spawn(move || {
            for reply in [
                &b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK"[..],
                b"HTTP/1.1 500 Internal\r\n\r\n",
            ] {
                let (mut c, _) = listener.accept().unwrap();
                let mut req = [0u8; 512];
                let n = c.read(&mut req).unwrap();
                assert!(String::from_utf8_lossy(&req[..n]).starts_with("GET /_ping HTTP/1.1\r\n"));
                c.write_all(reply).unwrap();
            }
        });
        assert!(ping(&url));
        assert!(!ping(&url));
        server.join().unwrap();
        assert!(!ping(&format!(
            "unix://{}",
            dir.path().join("none.sock").display()
        )));
        assert!(!ping("tcp://127.0.0.1:9"));
    }

    #[test]
    fn finch_specific_messages() {
        assert!(Engine::Finch.is_dockerfile_error("open /x/Dockerfile: No such file or directory"));
        assert!(!Engine::Docker.is_dockerfile_error("no such file or directory"));
        assert!(
            Engine::Docker.is_dockerfile_error("Cannot locate specified Dockerfile: Dockerfile")
        );
        assert_eq!(Engine::Docker.describe_pull_failure("denied"), "denied");
        assert_eq!(
            Engine::Finch.describe_pull_failure("sha256:4010abc"),
            "sha256:4010abc"
        );
        let d = Engine::Finch.describe_pull_failure("pull access denied");
        assert!(
            d.starts_with("pull access denied\nIf the registry requires sign-in"),
            "{d}"
        );
        assert!(Engine::Finch
            .describe_pull_failure("HTTP 429")
            .contains("finch login"));
        assert!(!is_registry_auth_failure("port 14290"));
    }

    #[test]
    fn registry_credentials_warning_only_for_an_unreadable_config() {
        let dir = tempfile::tempdir().unwrap();
        let h = Host {
            docker_config: Some(dir.path().display().to_string()),
            ..linux()
        };
        assert_eq!(h.registry_credentials_warning(), None);
        let missing = Host {
            docker_config: Some(dir.path().join("nope").display().to_string()),
            ..linux()
        };
        assert_eq!(missing.registry_credentials_warning(), None);
        // macOS reads ~/.finch/config.json when it is a JSON object.
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".finch")).unwrap();
        std::fs::write(home.path().join(".finch/config.json"), "{}").unwrap();
        let mac = Host {
            platform: Some(Platform::MacOs),
            home: Some(home.path().into()),
            ..Default::default()
        };
        assert!(mac.uses_finch_registry_config());
        assert!(!linux().uses_finch_registry_config());
    }

    #[test]
    fn finch_create_reply_without_warnings() {
        let r = b"HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n16\r\n{\"Id\":\"abc\"}          \r\n0\r\n\r\n";
        let (status, body) = parse_http_reply(r).unwrap();
        assert_eq!(status, 201);
        assert_eq!(String::from_utf8_lossy(&body).trim(), r#"{"Id":"abc"}"#);
        let r = b"HTTP/1.1 409 Conflict\r\nContent-Length: 20\r\n\r\n{\"message\":\"taken\"}";
        assert_eq!(parse_http_reply(r).unwrap().0, 409);
        assert_eq!(query_escape("sam a/b"), "sam%20a%2Fb");
    }

    /// Review r11 M1: a `DOCKER_HOST` naming finch-daemon under another spelling than the
    /// platform constant selects Docker (upstream compares strings), and the create reply
    /// then has no `Warnings`: it must still give the id.
    #[test]
    fn docker_host_spelling_of_finch_selects_docker() {
        for (platform, spelled) in [
            (Platform::Linux, "unix:///run/finch.sock"),
            (
                Platform::MacOs,
                "unix:///Applications/Finch/lima/data/finch/sock/finch.sock",
            ),
        ] {
            let h = Host {
                platform: Some(platform),
                docker_host: Some(spelled.into()),
                ..Default::default()
            };
            let (r, asked) = run(&h, &[spelled]);
            assert_eq!(r.unwrap().engine, Engine::Docker, "{spelled}");
            assert_eq!(asked, [spelled]);
            assert_eq!(Host::docker_url(spelled), spelled);
        }
    }

    #[tokio::test]
    async fn docker_engine_create_with_an_id_only_reply() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("finch-daemon.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            let (mut c, _) = listener.accept().await.unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            while !String::from_utf8_lossy(&req).contains("\"Image\"") {
                let n = c.read(&mut buf).await.unwrap();
                assert!(n > 0, "request ended early");
                req.extend_from_slice(&buf[..n]);
            }
            c.write_all(b"HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: 12\r\n\r\n{\"Id\":\"abc\"}")
                .await
                .unwrap();
            String::from_utf8_lossy(&req).into_owned()
        });
        let body = bollard::models::ContainerCreateBody {
            image: Some("img".into()),
            ..Default::default()
        };
        let r = create_container_on(path.to_str().unwrap(), Some("sam a"), body)
            .await
            .unwrap();
        assert_eq!(r.id, "abc");
        assert!(r.warnings.is_empty());
        let req = server.await.unwrap();
        assert!(
            req.starts_with("POST /containers/create?name=sam%20a HTTP/1.1\r\n"),
            "{req}"
        );
        // Docker's own reply shape still parses, warnings included.
        let r = create_reply(201, br#"{"Id":"d","Warnings":["w"]}"#).unwrap();
        assert_eq!((r.id.as_str(), r.warnings), ("d", vec!["w".to_owned()]));
        let e = create_reply(404, br#"{"message":"No such image: img"}"#).unwrap_err();
        assert!(e.to_string().contains("No such image: img"), "{e}");
    }

    #[test]
    fn admin_seam_never_overrides_an_existing_plist() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.amazon.samcli.plist");
        // No plist: the seam is the value (an empty one included), on every platform.
        for p in [Platform::MacOs, Platform::Linux] {
            assert_eq!(
                admin_config(p, Some("finch".into()), &plist).as_deref(),
                Some("finch")
            );
            assert_eq!(
                admin_config(p, Some(String::new()), &plist).as_deref(),
                Some("")
            );
            assert_eq!(admin_config(p, None, &plist), None);
        }
        // A plist exists: macOS reads it (here through plutil, absent on Linux: None), and
        // neither a value nor an empty seam replaces it.
        std::fs::write(&plist, "<plist/>").unwrap();
        let from_plist = read_macos_plist(&plist);
        for seam in [Some(String::new()), Some("docker".into()), None] {
            assert_eq!(admin_config(Platform::MacOs, seam, &plist), from_plist);
        }
        // Linux has no administrator plist: the seam still applies.
        assert_eq!(
            admin_config(Platform::Linux, Some("finch".into()), &plist).as_deref(),
            Some("finch")
        );
    }

    #[test]
    fn plist_values() {
        let xml = r#"<?xml version="1.0"?><plist version="1.0"><dict>
            <key>Other</key><string>docker</string>
            <key>DefaultContainerRuntime</key>
            <string>Finch</string></dict></plist>"#;
        assert_eq!(
            plist_string(xml, "DefaultContainerRuntime").as_deref(),
            Some("Finch")
        );
        assert_eq!(
            plist_string(
                "<key>DefaultContainerRuntime</key><true/>",
                "DefaultContainerRuntime"
            )
            .as_deref(),
            Some("True")
        );
        assert_eq!(
            plist_string("<key>X</key><string>a</string>", "DefaultContainerRuntime"),
            None
        );
    }
}
