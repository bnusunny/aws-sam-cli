//! `sam build --use-container`: `ApplicationBuilder._build_function_on_container`,
//! `samcli/local/docker/lambda_build_container.py` (`LambdaBuildContainer`) and the parts of
//! `ContainerManager` / `Container` a build uses, over bollard.
//!
//! The build runs the image's own `lambda-builders` (the Python one in
//! `public.ecr.aws/sam/build-<runtime>:latest-<arch>`) with the JSON-RPC request as its
//! argument; its stderr (the builder's log) streams to ours, its stdout is the response.
//! Build containers publish no ports and get no AWS credentials, only the
//! `--container-env-var(-file)` variables and `LAMBDA_BUILDERS_LOG_LEVEL` (as upstream).

use std::io::Write as _;
use std::path::{Path, PathBuf};

use bollard::models::{ContainerCreateBody, HostConfig};
use bollard::query_parameters::{
    AttachContainerOptions, CreateImageOptions, DownloadFromContainerOptions,
    RemoveContainerOptions,
};
use bollard::Docker;
use futures_util::StreamExt;
use serde_json::{json, Map, Value};

const BASE: &str = "/tmp/samcli";
/// `LambdaBuildContainer.get_container_dirs(...)["scratch_dir"]`.
pub(crate) const CONTAINER_SCRATCH_DIR: &str = "/tmp/samcli/scratch";
const IMAGE_URI_PREFIX: &str = "public.ecr.aws/sam/build";
/// `aws_lambda_builders.RPC_PROTOCOL_VERSION`, what SAM CLI 1.174.1 sends.
const PROTOCOL_VERSION: &str = "0.3";

/// One container build (`LambdaBuildContainer.__init__` inputs plus the manager's options).
pub struct ContainerBuild<'a> {
    /// The runtime `BuildContext.set_up` picked (Docker or Finch).
    pub client: &'a sam_local::engine::ContainerClient,
    pub language: &'a str,
    pub dependency_manager: Option<&'a str>,
    pub source_dir: &'a Path,
    pub manifest_path: &'a Path,
    pub runtime: &'a str,
    pub architecture: &'a str,
    /// Only `dotnet7` picks the image (`supports_specified_workflow`).
    pub specified_workflow: Option<&'a str>,
    pub options: Option<Map<String, Value>>,
    pub executable_search_paths: Option<Vec<PathBuf>>,
    pub mode: Option<String>,
    pub env_vars: Map<String, Value>,
    /// `--build-image` for this resource (or the global one).
    pub image: Option<String>,
    pub is_building_layer: bool,
    pub build_in_source: Option<bool>,
    pub mount_with_write: bool,
    pub build_dir: &'a Path,
    pub mount_symlinks: bool,
    /// Host directory the artifacts are copied into.
    pub artifacts_dir: &'a Path,
    pub skip_pull_image: bool,
    pub docker_network: Option<&'a str>,
}

/// `get_container_dirs`.
fn container_dirs(source_dir: &Path, manifest_dir: &Path) -> (String, String) {
    let source = format!("{BASE}/source");
    let manifest = if source_dir == manifest_dir {
        source.clone()
    } else {
        format!("{BASE}/manifest")
    };
    (source, manifest)
}

/// `pathlib.Path(p).resolve()` (non-strict).
fn resolve(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| crate::commands::common::abspath(p))
}

/// `patch_runtime`.
fn patch_runtime(rt: &str) -> String {
    let rt = if rt.starts_with("provided") {
        "provided"
    } else {
        rt
    };
    rt.replace(".al2023", "").replace(".al2", "")
}

/// `LambdaBuildContainer._get_image` / `get_image_tag`.
pub fn default_image(runtime: &str, architecture: &str) -> Result<String, String> {
    if !["x86_64", "arm64"].contains(&architecture) {
        return Err(format!(
            "'{architecture}' is not a valid architecture, it should be either 'x86_64' or 'arm64'"
        ));
    }
    Ok(format!(
        "{IMAGE_URI_PREFIX}-{runtime}:latest-{architecture}"
    ))
}

/// Python `str(value)` of a JSON value (docker-py formats env dicts as `k=str(v)`).
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Null => "None".into(),
        other => sam_template::pyjson::dumps(other, &Default::default()),
    }
}

/// The effective `uid[:gid]` (`EffectiveUser.to_effective_user_str`), from /proc.
fn effective_user() -> Option<String> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let field = |name: &str| {
        status
            .lines()
            .find(|l| l.starts_with(name))
            .and_then(|l| l.split_whitespace().nth(2))
            .map(str::to_owned)
    };
    let uid = field("Uid:")?;
    match field("Gid:") {
        Some(g) if uid != "0" && !g.is_empty() => Some(format!("{uid}:{g}")),
        _ => Some(uid),
    }
}

/// Run `fut` to completion on a private runtime (the build loop is synchronous).
pub fn block_on<F: std::future::Future + Send>(fut: F) -> F::Output
where
    F::Output: Send,
{
    std::thread::scope(|s| {
        s.spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime")
                .block_on(fut)
        })
        .join()
        .expect("container build thread")
    })
}

impl ContainerBuild<'_> {
    /// `_make_request`.
    fn request(&self, source: &str, manifest: &str) -> String {
        let manifest_name = self
            .manifest_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let manifest_dir = self.manifest_path.parent().unwrap_or(self.manifest_path);
        let search_paths = self.executable_search_paths.as_ref().map(|paths| {
            paths
                .iter()
                .map(|p| {
                    let abs = resolve(p);
                    if abs == self.source_dir {
                        source.to_owned()
                    } else if abs == manifest_dir {
                        manifest.to_owned()
                    } else {
                        p.to_string_lossy().into_owned()
                    }
                })
                .collect::<Vec<_>>()
        });
        json!({
            "jsonschema": "2.0",
            "id": 1,
            "method": "LambdaBuilder.build",
            "params": {
                "__protocol_version": PROTOCOL_VERSION,
                "capability": {
                    "language": self.language,
                    "dependency_manager": self.dependency_manager,
                    "application_framework": Value::Null,
                },
                "source_dir": source,
                "artifacts_dir": format!("{BASE}/artifacts"),
                "scratch_dir": format!("{BASE}/scratch"),
                "manifest_path": format!("{manifest}/{manifest_name}"),
                "runtime": patch_runtime(self.runtime),
                "optimizations": Value::Null,
                "options": self.options,
                "executable_search_paths": search_paths,
                "mode": self.mode,
                "architecture": self.architecture,
                "is_building_layer": self.is_building_layer,
                "experimental_flags": [],
                "build_in_source": self.build_in_source,
            }
        })
        .to_string()
    }

    /// `_build_function_on_container`: pull (unless skipped), create, start, stream the
    /// builder's log, parse its answer and copy the artifacts out; the container is always
    /// removed afterwards.
    pub async fn run(&self) -> Result<(), String> {
        let docker = self.client.docker.clone();
        // `is_docker_reachable`: a ping of the selected runtime.
        if docker.ping().await.is_err() {
            return Err(
                "Docker is unreachable. Docker needs to be running to build inside a container."
                    .into(),
            );
        }
        let source_dir = resolve(self.source_dir);
        let manifest_path = resolve(self.manifest_path);
        let manifest_dir = manifest_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| source_dir.clone());
        let (source, manifest) = container_dirs(&source_dir, &manifest_dir);
        let request = self.request(&source, &manifest);
        let image = match &self.image {
            Some(i) => i.clone(),
            None => default_image(
                self.specified_workflow.unwrap_or(self.runtime),
                self.architecture,
            )?,
        };
        self.ensure_image(&docker, &image).await?;

        // `Container.create`: the source mount, symlinks, then the additional volumes (later
        // entries for the same host path replace earlier ones, like the dict update upstream).
        let mode = if self.mount_with_write { "rw" } else { "ro" };
        tracing::info!(
            "Mounting {} as {source}:{mode},delegated, inside runtime container",
            source_dir.display()
        );
        let mut volumes: Vec<(String, String)> = vec![(
            source_dir.to_string_lossy().into_owned(),
            format!("{source}:{mode},delegated"),
        )];
        let mut put =
            |host: String, spec: String| match volumes.iter_mut().find(|(h, _)| *h == host) {
                Some(e) => e.1 = spec,
                None => volumes.push((host, spec)),
            };
        if self.mount_symlinks {
            for (host, bind) in mapped_symlinks(&source_dir, &source) {
                put(host, format!("{bind}:ro,delegated"));
            }
        }
        put(
            manifest_dir.to_string_lossy().into_owned(),
            format!("{manifest}:{mode}"),
        );
        let host_tmp_dir = self.mount_with_write.then(|| {
            self.build_dir
                .join(format!("tmp-{}", super::graph::uuid4().replace('-', "")))
        });
        // Ctrl-C from here on removes the container and the tmp dir (`finally`).
        crate::commands::interrupt::ensure_watcher();
        if let Some(t) = &host_tmp_dir {
            put(t.to_string_lossy().into_owned(), format!("{BASE}:{mode}"));
            crate::commands::interrupt::register_dir(t);
            std::fs::create_dir_all(t).map_err(|e| e.to_string())?;
        }
        let mut env: Vec<String> = self
            .env_vars
            .iter()
            .map(|(k, v)| format!("{k}={}", py_str(v)))
            .collect();
        let level = if tracing::enabled!(tracing::Level::DEBUG) {
            10
        } else {
            20
        };
        env.push(format!("LAMBDA_BUILDERS_LOG_LEVEL={level}"));
        let body = ContainerCreateBody {
            image: Some(image.clone()),
            cmd: Some(Vec::new()),
            entrypoint: Some(vec!["lambda-builders".into(), request]),
            working_dir: Some(source.clone()),
            env: Some(env),
            tty: Some(false),
            user: if self.mount_with_write {
                effective_user().filter(|u| u != "0")
            } else {
                None
            },
            host_config: Some(HostConfig {
                binds: Some(volumes.iter().map(|(h, s)| format!("{h}:{s}")).collect()),
                ..Default::default()
            }),
            ..Default::default()
        };
        // `Container.docker_client`: each build container validates the runtime again.
        sam_local::engine::replay_admin_logs();
        let created = sam_local::engine::create_container(None, body)
            .await
            .map_err(|e| {
                format!("Container creation failed: {e}, check template for potential issue")
            });
        let id = match created {
            Ok(c) => c.id,
            Err(e) => {
                if let Some(t) = &host_tmp_dir {
                    let _ = std::fs::remove_dir_all(t);
                    crate::commands::interrupt::unregister_dir(t);
                }
                return Err(e);
            }
        };
        crate::commands::interrupt::register_container(&id);
        tracing::info!("SAM_CONTAINER_ID: {id}");
        let result = self.run_created(&docker, &id, &image).await;
        crate::commands::interrupt::park_if_interrupted();
        // `ContainerManager.stop` (build: no shutdown event) -> `Container.delete`.
        let _ = docker
            .remove_container(
                &id,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;
        crate::commands::interrupt::unregister_container(&id);
        if let Some(t) = &host_tmp_dir {
            let _ = std::fs::remove_dir_all(t);
            crate::commands::interrupt::unregister_dir(t);
        }
        result
    }

    async fn run_created(&self, docker: &Docker, id: &str, image: &str) -> Result<(), String> {
        if let Some(net) = self.docker_network.filter(|n| *n != "host") {
            let connected = match docker
                .inspect_network(
                    net,
                    None::<bollard::query_parameters::InspectNetworkOptions>,
                )
                .await
            {
                Ok(_) => docker
                    .connect_network(
                        net,
                        bollard::models::NetworkConnectRequest {
                            container: Some(id.to_owned()),
                            ..Default::default()
                        },
                    )
                    .await
                    .is_ok(),
                Err(_) => false,
            };
            if !connected {
                // Upstream removes the container, swallows the APIError and then fails reading
                // its logs (a traceback with this message).
                return Err("Container does not exist. Cannot get logs for this container".into());
            }
        }
        docker
            .start_container(id, None::<bollard::query_parameters::StartContainerOptions>)
            .await
            .map_err(|e| e.to_string())?;
        let attach = docker
            .attach_container(
                id,
                Some(AttachContainerOptions {
                    stream: true,
                    logs: true,
                    stdout: true,
                    stderr: true,
                    ..Default::default()
                }),
            )
            .await
            .map_err(|e| e.to_string())?;
        let mut stdout = Vec::new();
        let mut out = attach.output;
        while let Some(chunk) = out.next().await {
            match chunk {
                Ok(bollard::container::LogOutput::StdOut { message }) => {
                    stdout.extend_from_slice(&message)
                }
                Ok(bollard::container::LogOutput::StdErr { message }) => {
                    let text = String::from_utf8_lossy(&message).replace('\r', "\n");
                    let mut e = std::io::stderr().lock();
                    let _ = e.write_all(text.as_bytes());
                    let _ = e.flush();
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::debug!("Failed to get the logs from the container: {e}");
                    break;
                }
            }
        }
        // A signal ended the stream: the watcher is removing the container and exits.
        crate::commands::interrupt::park_if_interrupted();
        let stdout = String::from_utf8_lossy(&stdout).into_owned();
        tracing::debug!("Build inside container returned response {stdout}");
        let artifacts = parse_response(&stdout, image)?;
        tracing::debug!(
            "Build inside container was successful. Copying artifacts from container to host"
        );
        self.copy_out(docker, id, &format!("{artifacts}/."), self.artifacts_dir)
            .await?;
        tracing::debug!("Build inside container succeeded");
        Ok(())
    }

    /// `ContainerManager.create`'s image step.
    async fn ensure_image(&self, docker: &Docker, image: &str) -> Result<(), String> {
        let local = docker.inspect_image(image).await.is_ok();
        if local && self.skip_pull_image {
            tracing::info!("Requested to skip pulling images ...\n");
            return Ok(());
        }
        if image.starts_with("samcli/lambda") {
            tracing::info!("Using local image: {image}.\n");
            return Ok(());
        }
        let (name, tag) = match image.split_once(':') {
            Some((n, t)) => (n, t.split(':').next().unwrap_or(t)),
            None => (image, "latest"),
        };
        let mut err = std::io::stderr();
        let _ = write!(err, "\nFetching {name}:{tag} container image...");
        let _ = err.flush();
        let mut stream = docker.create_image(
            Some(CreateImageOptions {
                from_image: Some(name.to_owned()),
                tag: Some(tag.to_owned()),
                ..Default::default()
            }),
            None,
            None,
        );
        let mut failure = None;
        while let Some(item) = stream.next().await {
            match item {
                Ok(info) => {
                    if let Some(e) = info.error {
                        failure = Some(e);
                    }
                }
                Err(e) => {
                    failure = Some(e.to_string());
                    break;
                }
            }
            let _ = write!(err, ".");
            let _ = err.flush();
        }
        let _ = writeln!(err);
        if let Some(e) = failure {
            if !local {
                let e = self.client.engine.describe_pull_failure(&e);
                return Err(format!(
                    "Could not find {image} image locally and failed to pull it: {e}"
                ));
            }
            tracing::info!(
                "Failed to download a new {image} image. Invoking with the already downloaded image."
            );
        }
        Ok(())
    }

    /// `Container.copy`: `get_archive` then extract into the host dir.
    async fn copy_out(
        &self,
        docker: &Docker,
        id: &str,
        from: &str,
        to: &Path,
    ) -> Result<(), String> {
        let mut stream = docker
            .download_from_container(id, Some(DownloadFromContainerOptions { path: from.into() }));
        let mut tar_bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(c) => tar_bytes.extend_from_slice(&c),
                // `FinchContainerClient.get_archive`: Finch may fail the archive call;
                // the artifacts are then read from the host side of a /tmp/samcli bind mount.
                Err(e)
                    if self.client.engine == sam_local::engine::Engine::Finch
                        && finch_archive_error(&e.to_string()) =>
                {
                    tracing::debug!(
                        "Standard get_archive failed for Finch, trying mount fallback: {e}"
                    );
                    tar_bytes = self.archive_from_mount(docker, id, from).await?;
                    break;
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        extract_copied(&tar_bytes, to, self.mount_symlinks)
    }
}

/// `Container.copy`'s `extract_tarfile(file_obj=fp, unpack_dir=to, mount_symlinks)`:
/// `filter="data"` unless `--mount-symlinks`, so a symlink the container planted (absolute,
/// or resolving outside `to`), a device file or a setuid bit does not reach the host.
fn extract_copied(tar_bytes: &[u8], to: &Path, mount_symlinks: bool) -> Result<(), String> {
    std::fs::create_dir_all(to).map_err(|e| e.to_string())?;
    if !mount_symlinks {
        return lambda_builders::utils::extract_tar_data(
            || Ok(tar::Archive::new(std::io::Cursor::new(tar_bytes))),
            to,
        )
        .map_err(|e| e.to_string());
    }
    let mut archive = tar::Archive::new(std::io::Cursor::new(tar_bytes));
    archive.set_preserve_permissions(true);
    archive.set_overwrite(true);
    archive.unpack(to).map_err(|e| e.to_string())
}

impl ContainerBuild<'_> {
    /// `_get_archive_from_mount`: a tar of the host path behind the container's /tmp/samcli
    /// bind mount that holds `path`.
    async fn archive_from_mount(
        &self,
        docker: &Docker,
        id: &str,
        path: &str,
    ) -> Result<Vec<u8>, String> {
        let info = docker
            .inspect_container(
                id,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
            .map_err(|e| e.to_string())?;
        let mounts: Vec<(String, String, String)> = info
            .mounts
            .unwrap_or_default()
            .into_iter()
            .map(|m| {
                (
                    m.typ.map(|t| t.to_string()).unwrap_or_default(),
                    m.source.unwrap_or_default(),
                    m.destination.unwrap_or_default(),
                )
            })
            .collect();
        let host = finch_mount_host_path(&mounts, path)
            .ok_or_else(|| format!("Could not find artifacts in Finch mounts for path: {path}"))?;
        archive_dir(&host)
    }
}

/// `tarfile.add(host, arcname=".")`: the tree under `.`, symlinks stored as symlinks (tar's
/// default `follow_symlinks(true)` would copy their targets, from outside the tree too).
fn archive_dir(host: &Path) -> Result<Vec<u8>, String> {
    let mut b = tar::Builder::new(Vec::new());
    b.follow_symlinks(false);
    b.append_dir_all(".", host).map_err(|e| e.to_string())?;
    b.into_inner().map_err(|e| e.to_string())
}

/// The errors `FinchContainerClient.get_archive` works around.
fn finch_archive_error(e: &str) -> bool {
    ["mount-snapshot", "no such file or directory"]
        .iter()
        .any(|i| e.contains(i))
}

/// `_get_archive_from_mount`'s lookup: the first existing host path of a bind mount whose
/// destination contains `/tmp/samcli` (`path` with the destination replaced by its source).
fn finch_mount_host_path(mounts: &[(String, String, String)], path: &str) -> Option<PathBuf> {
    mounts.iter().find_map(|(typ, source, dest)| {
        if typ != "bind" || !dest.contains(BASE) {
            return None;
        }
        let rel = path.replace(dest.as_str(), "");
        let host = Path::new(source).join(rel.trim_start_matches('/'));
        host.exists().then_some(host)
    })
}

/// `_create_mapped_symlink_files` with `--mount-symlinks`: each top-level symlink in the
/// source dir is mounted at its place in the container.
fn mapped_symlinks(host_dir: &Path, working_dir: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(host_dir) else {
        return out;
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        if !e.file_type().is_ok_and(|t| t.is_symlink()) {
            continue;
        }
        let resolved = std::fs::canonicalize(e.path()).unwrap_or_else(|_| e.path());
        let bind = format!("{working_dir}/{}", e.file_name().to_string_lossy());
        tracing::info!(
            "Mounting resolved symlink ({} -> {}) as {bind}:ro,delegated, inside runtime container",
            e.path().display(),
            resolved.display()
        );
        out.push((resolved.to_string_lossy().into_owned(), bind));
    }
    out
}

/// `_parse_builder_response`: the artifacts dir in the container, or the mapped error.
fn parse_response(stdout: &str, image: &str) -> Result<String, String> {
    let resp: Value = serde_json::from_str(stdout).map_err(|e| {
        tracing::error!("Builder crashed: {stdout}");
        e.to_string()
    })?;
    if let Some(err) = resp.get("error") {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        return Err(match code {
            400..=499 => msg,
            505 | -32601 => format!(
                "You are running an outdated version of container '{image}' that is not compatible with this version of SAM CLI. Please upgrade to continue with build. Reason: '{msg}'"
            ),
            _ => msg,
        });
    }
    resp.get("result")
        .and_then(|r| r.get("artifacts_dir"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "Builder response has no artifacts_dir".into())
}

/// `process_env_var`: `--container-env-var` into `{"Parameters": {...}, "<Function>": {...}}`;
/// malformed entries are logged and skipped.
pub fn process_env_var(items: &[String]) -> Map<String, Value> {
    let mut out: Map<String, Value> = Map::new();
    for item in items {
        let (name, value) = match item.split_once('=') {
            Some((k, v)) => (Some(k.trim().to_owned()), v.trim().to_owned()),
            None => (None, item.trim().to_owned()),
        };
        let Some(mut name) = name.filter(|n| !n.is_empty() && !value.is_empty()) else {
            tracing::error!("Invalid command line --container-env-var input {item}, skipped");
            continue;
        };
        let mut location = "Parameters".to_owned();
        if let Some((loc, n)) = name.clone().split_once('.') {
            if loc.trim().is_empty() || n.trim().is_empty() {
                tracing::error!("Invalid command line --container-env-var input {item}, skipped");
                continue;
            }
            location = loc.to_owned();
            name = n.to_owned();
        }
        let entry = out
            .entry(location)
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(m) = entry.as_object_mut() {
            m.insert(name, Value::String(value));
        }
    }
    out
}

/// `process_image_options`: `--build-image [Function=]uri`; the `None` key is `""` here.
pub fn process_image_options(items: &[String]) -> Result<Vec<(Option<String>, String)>, String> {
    let mut out: Vec<(Option<String>, String)> = Vec::new();
    for item in items {
        let (name, uri) = match item.split_once('=') {
            Some((k, v)) => (Some(k.trim().to_owned()), v.trim().to_owned()),
            None => (None, item.trim().to_owned()),
        };
        if uri.is_empty() {
            return Err(format!("Invalid command line image input {item}."));
        }
        match out.iter_mut().find(|(n, _)| *n == name) {
            Some(e) => e.1 = uri,
            None => out.push((name, uri)),
        }
    }
    Ok(out)
}

/// `_make_env_vars`: global (file, then command line), then per-resource (file, then command
/// line); a non-object entry is an error.
pub fn make_env_vars(
    name: &str,
    file: &Map<String, Value>,
    inline: &Map<String, Value>,
) -> Result<Map<String, Value>, String> {
    for v in file.values().chain(inline.values()) {
        if !v.is_object() {
            return Err(format!(
                "Environment variables {} in incorrect format",
                sam_template::pyjson::dumps(v, &Default::default())
            ));
        }
    }
    let mut out = Map::new();
    for src in [
        file.get("Parameters"),
        inline.get("Parameters"),
        file.get(name),
        inline.get(name),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(m) = src.as_object() {
            for (k, v) in m {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The r24 F01 archive: what a container's `get_archive` could hand back.
    fn planted(link: (&str, &str), suid: &str) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_size(2);
        h.set_mode(0o4755);
        b.append_data(&mut h, suid, &b"#!"[..]).unwrap();
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_size(0);
        h.set_mode(0o777);
        b.append_link(&mut h, link.0, link.1).unwrap();
        b.into_inner().unwrap()
    }

    /// r24 F01 PoC (`container_copy_out::absolute_symlink_and_setuid_survive`): without
    /// `--mount-symlinks` the copy-out goes through the "data" filter, as upstream's
    /// `extract_tarfile(..., mount_symlinks=False)`: the absolute symlink is refused with
    /// Python 3.12's `AbsoluteLinkError` text and the setuid bit is stripped.
    #[test]
    fn copy_out_refuses_planted_links_and_strips_setuid() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let to = dir.path().join("build");
        let bytes = planted(("artifacts/creds", "/etc/hostname"), "artifacts/suid");
        let err = extract_copied(&bytes, &to, false).unwrap_err();
        assert_eq!(err, "'artifacts/creds' is a link to an absolute path");
        assert!(std::fs::symlink_metadata(to.join("artifacts/creds")).is_err());
        let mode = std::fs::metadata(to.join("artifacts/suid"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o7777, 0o755);
        // A relative link resolving outside `to` is refused as well.
        let up = planted(("artifacts/up", "../../outside"), "artifacts/x");
        let err = extract_copied(&up, &dir.path().join("b2"), false).unwrap_err();
        assert!(
            err.starts_with("'artifacts/up' would link to '")
                && err.ends_with("which is outside the destination"),
            "{err}"
        );
    }

    /// `--mount-symlinks` keeps upstream's unfiltered `extractall`.
    #[test]
    fn copy_out_with_mount_symlinks_is_unfiltered() {
        let dir = tempfile::tempdir().unwrap();
        let to = dir.path().join("build");
        let bytes = planted(("artifacts/creds", "/etc/hostname"), "artifacts/suid");
        extract_copied(&bytes, &to, true).unwrap();
        assert_eq!(
            std::fs::read_link(to.join("artifacts/creds")).unwrap(),
            Path::new("/etc/hostname")
        );
    }

    /// Review r11 m5: the Finch archive fallback keeps a symlink a symlink.
    #[test]
    fn finch_archive_fallback_stores_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, "secret").unwrap();
        let tree = dir.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(tree.join("app.py"), "x").unwrap();
        std::os::unix::fs::symlink(&outside, tree.join("link")).unwrap();
        let bytes = archive_dir(&tree).unwrap();
        let mut a = tar::Archive::new(&bytes[..]);
        let mut seen = Vec::new();
        for e in a.entries().unwrap() {
            let e = e.unwrap();
            let p = e.path().unwrap().display().to_string();
            if p.ends_with("link") {
                assert!(e.header().entry_type().is_symlink(), "{p}");
                assert_eq!(e.link_name().unwrap().unwrap(), outside);
            }
            seen.push(p);
        }
        assert!(seen.iter().any(|p| p.ends_with("app.py")), "{seen:?}");
        assert!(seen.iter().any(|p| p.ends_with("link")), "{seen:?}");
    }

    #[test]
    fn finch_archive_fallback_finds_the_bind_mount() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("artifacts")).unwrap();
        let src = dir.path().display().to_string();
        let mounts = vec![
            (
                "volume".to_owned(),
                "/x".to_owned(),
                "/tmp/samcli/out".to_owned(),
            ),
            (
                "bind".to_owned(),
                "/elsewhere".to_owned(),
                "/opt".to_owned(),
            ),
            (
                "bind".to_owned(),
                src.clone(),
                "/tmp/samcli/source".to_owned(),
            ),
        ];
        assert_eq!(
            finch_mount_host_path(&mounts, "/tmp/samcli/source/artifacts"),
            Some(dir.path().join("artifacts"))
        );
        // Upstream's replace leaves a path outside the mount as is: no host path.
        assert_eq!(
            finch_mount_host_path(&mounts, "/tmp/samcli/artifacts/."),
            None
        );
        assert!(finch_archive_error(
            "open mount-snapshot: no such file or directory"
        ));
        assert!(!finch_archive_error("409 conflict"));
    }

    #[test]
    fn env_var_processing_follows_upstream() {
        let m = process_env_var(&[
            "Fn.A=1".into(),
            "B=2".into(),
            "NOVALUE".into(),
            ".X=1".into(),
            "C=".into(),
        ]);
        assert_eq!(
            Value::Object(m),
            json!({"Fn": {"A": "1"}, "Parameters": {"B": "2"}})
        );
    }

    #[test]
    fn image_options_and_default_image() {
        assert_eq!(
            process_image_options(&["img".into(), "Fn=x".into()]).unwrap(),
            vec![(None, "img".into()), (Some("Fn".into()), "x".into())]
        );
        assert_eq!(
            process_image_options(&["Fn=".into()]).unwrap_err(),
            "Invalid command line image input Fn=."
        );
        assert_eq!(
            default_image("python3.12", "x86_64").unwrap(),
            "public.ecr.aws/sam/build-python3.12:latest-x86_64"
        );
        assert_eq!(patch_runtime("provided.al2023"), "provided");
        assert_eq!(patch_runtime("java8.al2"), "java8");
    }

    #[test]
    fn env_var_priority() {
        let file = json!({"Parameters": {"A": "f", "B": "f"}, "Fn": {"C": "f"}});
        let inline = json!({"Parameters": {"B": "i"}, "Fn": {"C": "i"}});
        let m =
            make_env_vars("Fn", file.as_object().unwrap(), inline.as_object().unwrap()).unwrap();
        assert_eq!(Value::Object(m), json!({"A": "f", "B": "i", "C": "i"}));
    }
}
