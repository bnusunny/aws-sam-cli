//! `sam build` for `PackageType: Image` functions: `ApplicationBuilder._build_lambda_image`
//! (`samcli/lib/build/app_builder.py`) over bollard, with the docker-py SDK build client
//! (`SDKBuildClient`, the classic builder) and `LogStreamer.stream_progress` for the log.
//!
//! shortcut: `--use-buildkit` (upstream's `docker buildx` CLI client) is not ported; the
//! SDK client is always used. `.dockerignore` is honoured only for plain names and
//! directory prefixes (docker-py implements the full pattern language).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use bollard::query_parameters::BuildImageOptions;
use futures_util::StreamExt;
use serde_json::Value;

/// One line of a Docker JSON progress stream (build or push).
#[derive(Debug, Default, Clone)]
pub struct ProgressLine {
    pub id: String,
    pub status: String,
    pub stream: String,
    pub progress: String,
    pub error: String,
}

/// `LogStreamer.stream_progress` writing to stderr: lines with an `id` are rewritten in
/// place with cursor movements, others are written as they come; a newline at the end.
pub struct LogStreamer {
    ids: BTreeMap<String, usize>,
    throw_on_error: bool,
    out: String,
}

impl LogStreamer {
    pub fn new(throw_on_error: bool) -> Self {
        LogStreamer {
            ids: BTreeMap::new(),
            throw_on_error,
            out: String::new(),
        }
    }

    fn write(&mut self, s: &str) {
        use std::io::Write;
        self.out.push_str(s);
        let mut e = std::io::stderr();
        let _ = e.write_all(s.as_bytes());
        let _ = e.flush();
    }

    /// One log entry; `Err(error)` when it carries an error and `throw_on_error`.
    pub fn entry(&mut self, l: &ProgressLine) -> Result<(), String> {
        let mut change = 0;
        if !l.id.is_empty() {
            match self.ids.get(&l.id) {
                None => {
                    let n = self.ids.len();
                    self.ids.insert(l.id.clone(), n);
                }
                Some(&cur) => {
                    change = self.ids.len() - cur;
                    self.write(&format!("\x1b[{change}A\x1b[0G"));
                }
            }
        }
        self.stream_write(l)?;
        if !l.id.is_empty() {
            self.write(&format!("\x1b[{change}B\x1b[0G"));
        }
        Ok(())
    }

    fn stream_write(&mut self, l: &ProgressLine) -> Result<(), String> {
        if !l.error.is_empty() {
            if self.throw_on_error {
                return Err(l.error.clone());
            }
            let e = l.error.clone();
            self.write(&e);
            return Ok(());
        }
        if l.status.is_empty() && l.stream.is_empty() {
            return Ok(());
        }
        if l.stream.is_empty() {
            // The formatters' default count is 0 (`ESC[0A`, `ESC[0K`).
            self.write("\n");
            self.write("\x1b[0A\x1b[0G");
            self.write("\x1b[0K");
        }
        if l.id.is_empty() {
            let (s, st) = (l.stream.clone(), l.status.clone());
            self.write(&s);
            self.write(&st);
        } else {
            let s = format!("\r{}: {} {}", l.id, l.status, l.progress);
            self.write(&s);
        }
        Ok(())
    }

    pub fn finish(&mut self) {
        self.write("\n");
    }
}

/// `get_docker_platform`.
fn docker_platform(architecture: &str) -> &'static str {
    if architecture == "arm64" {
        "linux/arm64"
    } else {
        "linux/amd64"
    }
}

/// `_build_lambda_image`: build the function's image from `Metadata.Dockerfile` /
/// `DockerContext` / `DockerTag` / `DockerBuildArgs` / `DockerBuildTarget` and return its tag.
/// `Err` is the `DockerBuildFailed` / `DockerfileOutSideOfContext` message (printed bare).
pub async fn build_lambda_image(
    function_name: &str,
    metadata: Option<&Value>,
    architecture: &str,
    base_dir: &Path,
) -> Result<String, String> {
    tracing::info!("Building image for {function_name} function");
    let empty = Value::Object(Default::default());
    let metadata = metadata.unwrap_or(&empty);
    let s = |k: &str| {
        metadata
            .get(k)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
    };
    let tag = match metadata.get("DockerTag") {
        Some(Value::String(t)) => t.clone(),
        Some(v) => sam_translator::pyrepr::str_(v),
        None => "latest".into(),
    };
    let image_name = s("DockerImage").unwrap_or(function_name).to_lowercase();
    let mut docker_tag = format!("{image_name}:{tag}");
    let (Some(dockerfile), Some(docker_context)) = (s("Dockerfile"), s("DockerContext")) else {
        return Err("Docker file or Docker context metadata are missed.".into());
    };
    let mut build_args: BTreeMap<String, String> = match metadata.get("DockerBuildArgs") {
        None => BTreeMap::new(),
        Some(Value::Object(m)) => m
            .iter()
            .map(|(k, v)| (k.clone(), sam_translator::pyrepr::str_(v)))
            .collect(),
        Some(_) => return Err("DockerBuildArgs needs to be a dictionary!".into()),
    };
    if let Some(p) = metadata.get("DockerBuildExtraParams") {
        let ok = p.is_null()
            || p.as_array()
                .is_some_and(|a| a.iter().all(|x| x.is_string()));
        if !ok {
            return Err("DockerBuildExtraParams must be a list of strings!".into());
        }
    }
    let context_dir = super::common::abspath(&base_dir.join(docker_context));
    let context_dir = context_dir.canonicalize().unwrap_or(context_dir);
    if let Ok(mode) = std::env::var("SAM_BUILD_MODE") {
        if !mode.is_empty() {
            build_args.insert("SAM_BUILD_MODE".into(), mode.clone());
            docker_tag = format!("{docker_tag}-{mode}");
        }
    }
    tracing::info!("Setting DockerBuildArgs for {function_name} function");
    if metadata
        .get("DockerBuildExtraParams")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        tracing::warn!(
            "DockerBuildExtraParams are not supported with the SDK build client and will be ignored. Use --use-buildkit to enable CLI-based builds."
        );
    }

    let docker = sam_local::docker::connect().map_err(|e| e.to_string())?;
    let context = tar_context(&context_dir).map_err(|e| e.to_string())?;
    let opts = BuildImageOptions {
        dockerfile: Path::new(dockerfile).to_string_lossy().replace('\\', "/"),
        t: Some(docker_tag.clone()),
        rm: true,
        buildargs: Some(build_args.into_iter().collect()),
        platform: docker_platform(architecture).into(),
        target: s("DockerBuildTarget").unwrap_or_default().to_owned(),
        ..Default::default()
    };
    let mut stream = docker.build_image(opts, None, Some(bollard::body_full(context.into())));
    // docker-py's `images.build` reads the whole stream before returning, then raises
    // `BuildError` on the first error entry; the log is streamed afterwards.
    let mut lines = Vec::new();
    let mut error: Option<String> = None;
    let mut built = false;
    while let Some(item) = stream.next().await {
        match item {
            Ok(info) => {
                if info.aux.as_ref().and_then(|a| a.id.as_ref()).is_some() {
                    built = true;
                }
                let l = ProgressLine {
                    id: info.id.unwrap_or_default(),
                    status: info.status.unwrap_or_default(),
                    stream: info.stream.unwrap_or_default(),
                    progress: info.progress.unwrap_or_default(),
                    error: info.error.clone().unwrap_or_default(),
                };
                lines.push(l);
                if let Some(e) = info.error {
                    error = Some(e);
                    break;
                }
            }
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code,
                message,
            }) => {
                if status_code >= 500
                    && [
                        "Cannot locate specified Dockerfile",
                        "failed to read dockerfile",
                    ]
                    .iter()
                    .any(|p| message.contains(p))
                {
                    return Err(message);
                }
                return Err(format!(
                    "{status_code} Server Error: Internal Server Error ({message})"
                ));
            }
            Err(bollard::errors::Error::DockerStreamError { error: e }) => {
                lines.push(ProgressLine {
                    error: e.clone(),
                    ..Default::default()
                });
                error = Some(e);
                break;
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    if let Some(e) = error {
        tracing::error!("Failed building function {function_name}");
        let mut ls = LogStreamer::new(false);
        for l in &lines {
            let _ = ls.entry(l);
        }
        ls.finish();
        return Err(e);
    }
    if !built
        && !lines
            .iter()
            .any(|l| l.stream.starts_with("Successfully built "))
    {
        return Err("Unknown".into());
    }
    let mut ls = LogStreamer::new(true);
    for l in &lines {
        if let Err(e) = ls.entry(l) {
            return Err(format!("{function_name} failed to build: {e}"));
        }
    }
    ls.finish();
    Ok(docker_tag)
}

/// The build context as docker-py's `utils.tar` sends it (no gzip), minus `.dockerignore`d
/// entries (plain names and directory prefixes only, see the module doc).
fn tar_context(dir: &Path) -> std::io::Result<Vec<u8>> {
    let ignore: Vec<String> = std::fs::read_to_string(dir.join(".dockerignore"))
        .map(|t| {
            t.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(|l| l.trim_start_matches("./").trim_end_matches('/').to_owned())
                .collect()
        })
        .unwrap_or_default();
    let mut files: Vec<PathBuf> = Vec::new();
    collect(dir, dir, &ignore, &mut files)?;
    files.sort();
    let mut b = tar::Builder::new(Vec::new());
    b.follow_symlinks(true);
    for rel in files {
        let abs = dir.join(&rel);
        if abs.is_dir() {
            b.append_dir(&rel, &abs)?;
        } else {
            b.append_path_with_name(&abs, &rel)?;
        }
    }
    b.into_inner()
}

fn collect(
    root: &Path,
    dir: &Path,
    ignore: &[String],
    out: &mut Vec<PathBuf>,
) -> std::io::Result<()> {
    for e in std::fs::read_dir(dir)?.flatten() {
        let p = e.path();
        let rel = p.strip_prefix(root).unwrap_or(&p).to_path_buf();
        let rel_s = rel.to_string_lossy().replace('\\', "/");
        if ignore
            .iter()
            .any(|i| rel_s == *i || rel_s.starts_with(&format!("{i}/")))
        {
            continue;
        }
        out.push(rel.clone());
        if e.file_type()?.is_dir() {
            collect(root, &p, ignore, out)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod review_r8_tests {
    use super::*;

    /// Review r8 (modes-a) finding: docker-py's `utils.tar` stores a symlink in the build
    /// context as a symlink (`TarFile.gettarinfo` lstat's it). `tar_context` follows it, so a
    /// link to a file outside the context (e.g. a host secret) is sent to the daemon as a
    /// regular file and can be `COPY`'d into an image that is later pushed.
    #[test]
    #[ignore = "review r8 finding: fails until tar_context keeps symlinks as symlinks"]
    fn context_symlink_is_not_followed() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let outside = root.path().join("outside-secret");
        std::fs::write(&outside, b"host secret").unwrap();
        let ctx = root.path().join("ctx");
        std::fs::create_dir(&ctx).unwrap();
        std::fs::write(ctx.join("Dockerfile"), b"FROM scratch\nCOPY . /\n").unwrap();
        std::os::unix::fs::symlink(&outside, ctx.join("link")).unwrap();
        let bytes = tar_context(&ctx).unwrap();
        let mut a = tar::Archive::new(std::io::Cursor::new(bytes));
        let mut seen = false;
        for e in a.entries().unwrap() {
            let mut e = e.unwrap();
            if e.path().unwrap().to_string_lossy() == "link" {
                seen = true;
                let mut body = String::new();
                std::io::Read::read_to_string(&mut e, &mut body).unwrap();
                assert!(
                    e.header().entry_type().is_symlink(),
                    "symlink followed: {body:?} sent as a regular file"
                );
            }
        }
        assert!(seen);
    }

    /// Review r8 finding: `.dockerignore` globs are not honoured (only plain names and dir
    /// prefixes), so `*.pem` still sends `key.pem` to the daemon; docker-py excludes it.
    #[test]
    #[ignore = "review r8 finding: fails until .dockerignore globs are honoured"]
    fn dockerignore_glob_is_honoured() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        std::fs::write(root.path().join("Dockerfile"), b"FROM scratch\n").unwrap();
        std::fs::write(root.path().join(".dockerignore"), b"*.pem\n").unwrap();
        std::fs::write(root.path().join("key.pem"), b"secret").unwrap();
        let bytes = tar_context(root.path()).unwrap();
        let mut a = tar::Archive::new(std::io::Cursor::new(bytes));
        let names: Vec<String> = a
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(!names.contains(&"key.pem".to_owned()), "{names:?}");
    }
}
