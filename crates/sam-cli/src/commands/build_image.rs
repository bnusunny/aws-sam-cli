//! `sam build` for `PackageType: Image` functions: `ApplicationBuilder._build_lambda_image`
//! (`samcli/lib/build/app_builder.py`) over bollard, with the docker-py SDK build client
//! (`SDKBuildClient`, the classic builder) and `LogStreamer.stream_progress` for the log.
//!
//! `--use-buildkit` runs upstream's `CLIBuildClient` for the selected runtime
//! (`sam_local::engine`): `docker buildx build ... --load` for Docker, `finch build` for Finch.
//! The SDK build context is docker-py's `utils.tar` (its `.dockerignore` `PatternMatcher`,
//! symlinks stored as symlinks, never followed).

use std::collections::BTreeMap;
use std::path::Path;

use bollard::query_parameters::BuildImageOptions;
use futures_util::StreamExt;
use sam_local::engine::{ContainerClient, Engine};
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

/// Why an image build stopped.
#[derive(Debug)]
pub enum BuildImageError {
    /// `DockerBuildFailed` / `DockerfileOutSideOfContext`: "Build Failed", then the message.
    Failed(String),
    /// A plain `UserException` raised past the build-failure handlers:
    /// `BuildkitNotAvailableException`, or no container runtime
    /// (`ContainerNotReachableException` / `ContainerEnforcementException`).
    BuildkitUnavailable(String),
}

impl From<String> for BuildImageError {
    fn from(s: String) -> Self {
        BuildImageError::Failed(s)
    }
}

impl From<&str> for BuildImageError {
    fn from(s: &str) -> Self {
        BuildImageError::Failed(s.into())
    }
}

/// `CLIBuildClient.build_image`.
struct CliBuild<'a> {
    engine: Engine,
    path: &'a Path,
    dockerfile: &'a str,
    tag: &'a str,
    buildargs: &'a BTreeMap<String, String>,
    platform: &'a str,
    target: Option<&'a str>,
    extra_params: &'a [String],
}

impl CliBuild<'_> {
    /// `CLIBuildClient.is_available(engine_type)`.
    fn check_available(engine: Engine) -> Result<(), BuildImageError> {
        let unavailable = |m: &str| Err(BuildImageError::BuildkitUnavailable(m.into()));
        let (cli, probe, missing, broken): (_, &[&str], _, _) = match engine {
            Engine::Docker => (
                "docker",
                &["buildx", "version"],
                "Docker CLI not found",
                "docker buildx plugin not available",
            ),
            Engine::Finch => (
                "finch",
                &["version"],
                "Finch CLI not found",
                "finch CLI not working",
            ),
        };
        if which(cli).is_none() {
            return unavailable(missing);
        }
        let ok = std::process::Command::new(cli)
            .args(probe)
            .stdin(std::process::Stdio::null())
            .output()
            .is_ok_and(|o| o.status.success());
        if !ok {
            return unavailable(broken);
        }
        Ok(())
    }

    /// The build argv after the CLI name: `buildx build ... --load` (Docker) or
    /// `build ...` (Finch).
    fn argv(&self) -> Vec<String> {
        let path = self.path.display().to_string();
        let dockerfile = self.dockerfile.replace('\\', "/");
        let dockerfile = if Path::new(&dockerfile).is_absolute() {
            dockerfile
        } else {
            Path::new(&path).join(&dockerfile).display().to_string()
        };
        let docker = self.engine == Engine::Docker;
        let mut cmd: Vec<String> = Vec::new();
        if docker {
            cmd.push("buildx".into());
        }
        cmd.extend(["build", "-f", &dockerfile, "-t", self.tag].map(String::from));
        if docker {
            cmd.extend(["--provenance=false", "--sbom=false", "--load"].map(String::from));
        }
        cmd.extend(["--platform".to_owned(), self.platform.to_owned()]);
        for (k, v) in self.buildargs {
            cmd.extend(["--build-arg".to_owned(), format!("{k}={v}")]);
        }
        if let Some(t) = self.target {
            cmd.extend(["--target".to_owned(), t.to_owned()]);
        }
        cmd.push("--rm".into());
        cmd.extend(self.extra_params.iter().cloned());
        cmd.push(path);
        cmd
    }

    /// Run the build, then stream its merged stdout/stderr as `{"stream": line}` entries
    /// (`_stream_lambda_image_build_logs`), as upstream does once the process has exited.
    fn run(&self, function_name: &str) -> Result<(), BuildImageError> {
        Self::check_available(self.engine)?;
        let cli = self.engine.as_str();
        let argv = self.argv();
        tracing::debug!("Executing build command: {cli} {}", argv.join(" "));
        // `stderr=subprocess.STDOUT`: both streams share one pipe, in write order (a socket
        // pair, as `std::io::pipe` is above the MSRV).
        let (mut reader, writer) =
            std::os::unix::net::UnixStream::pair().map_err(|e| e.to_string())?;
        let writer = std::os::fd::OwnedFd::from(writer);
        let mut child = std::process::Command::new(cli)
            .args(&argv)
            .stdin(std::process::Stdio::null())
            .stdout(writer.try_clone().map_err(|e| e.to_string())?)
            .stderr(writer)
            .spawn()
            .map_err(|e| e.to_string())?;
        // Bytes, then lossy: a non-UTF-8 log must not leave the child unwaited (upstream's
        // `text=True` would raise UnicodeDecodeError instead; review r10/w4 F10).
        let mut raw = Vec::new();
        let read = std::io::Read::read_to_end(&mut reader, &mut raw);
        let status = child.wait().map_err(|e| e.to_string())?;
        read.map_err(|e| e.to_string())?;
        let out = String::from_utf8_lossy(&raw);
        let lines: Vec<ProgressLine> = out
            .split_inclusive('\n')
            .map(|l| ProgressLine {
                stream: l.to_owned(),
                ..Default::default()
            })
            .collect();
        if !status.success() {
            tracing::error!("Failed building function {function_name}");
            let mut ls = LogStreamer::new(false);
            for l in &lines {
                let _ = ls.entry(l);
            }
            ls.finish();
            // `str(docker.errors.BuildError(reason, build_log))` is the reason.
            let code = status.code().unwrap_or(-1);
            return Err(format!("Build failed with exit code {code}").into());
        }
        let mut ls = LogStreamer::new(true);
        for l in &lines {
            ls.entry(l)
                .map_err(|e| format!("{function_name} failed to build: {e}"))?;
        }
        ls.finish();
        Ok(())
    }
}

/// `shutil.which`.
fn which(name: &str) -> Option<std::path::PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join(name))
            .find(|p| p.is_file())
    })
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
    use_buildkit: bool,
    client: &mut Option<ContainerClient>,
) -> Result<String, BuildImageError> {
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
    // `_get_image_build_client`: the runtime (`_validated_container_client`), picked once per
    // build; none is raised as is (no "Build Failed").
    if client.is_none() {
        *client = Some(
            sam_local::engine::create()
                .map_err(|e| BuildImageError::BuildkitUnavailable(e.message))?,
        );
    }
    let client = client.as_ref().expect("set above");
    if use_buildkit {
        let extra: Vec<String> = metadata
            .get("DockerBuildExtraParams")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let cli = CliBuild {
            engine: client.engine,
            path: &context_dir,
            dockerfile,
            tag: &docker_tag,
            buildargs: &build_args,
            platform: docker_platform(architecture),
            target: s("DockerBuildTarget"),
            extra_params: &extra,
        };
        return cli.run(function_name).map(|()| docker_tag);
    }
    if metadata
        .get("DockerBuildExtraParams")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        tracing::warn!(
            "DockerBuildExtraParams are not supported with the SDK build client and will be ignored. Use --use-buildkit to enable CLI-based builds."
        );
    }

    let docker = client.docker.clone();
    let (context, dockerfile) = tar_context(&context_dir, dockerfile).map_err(|e| e.to_string())?;
    let opts = BuildImageOptions {
        dockerfile: dockerfile.replace('\\', "/"),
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
                if status_code >= 500 && client.engine.is_dockerfile_error(&message) {
                    return Err(message.into());
                }
                return Err(format!(
                    "{status_code} Server Error: Internal Server Error ({message})"
                )
                .into());
            }
            Err(bollard::errors::Error::DockerStreamError { error: e }) => {
                lines.push(ProgressLine {
                    error: e.clone(),
                    ..Default::default()
                });
                error = Some(e);
                break;
            }
            Err(e) => return Err(e.to_string().into()),
        }
    }
    if let Some(e) = error {
        tracing::error!("Failed building function {function_name}");
        let mut ls = LogStreamer::new(false);
        for l in &lines {
            let _ = ls.entry(l);
        }
        ls.finish();
        return Err(e.into());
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
            return Err(format!("{function_name} failed to build: {e}").into());
        }
    }
    ls.finish();
    Ok(docker_tag)
}

/// The build context as docker-py's `utils.tar` sends it (no gzip): `exclude_paths` with
/// the `.dockerignore` patterns plus `!<dockerfile>`, then `create_archive`, which stores
/// every entry by `lstat` (`TarFile.gettarinfo`). A symlink is sent as a symlink and a
/// symlinked directory is never descended into, so nothing outside `dir` reaches the daemon.
/// Returns the archive and the `dockerfile` value to send: a Dockerfile outside the
/// context is added as `.dockerfile.<hex>` (docker-py's `process_dockerfile`).
fn tar_context(dir: &Path, dockerfile: &str) -> std::io::Result<(Vec<u8>, String)> {
    // `api/build.py`: lines stripped, empty and `#` lines dropped; `None` when absent.
    let exclude: Option<Vec<String>> = match std::fs::read(dir.join(".dockerignore")) {
        Ok(b) => Some(
            String::from_utf8_lossy(&b)
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(str::to_owned)
                .collect(),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let (dockerfile, extra_dockerfile) = process_dockerfile(dir, dockerfile)?;
    let mut extra: Vec<(String, Vec<u8>)> = Vec::new();
    if let Some(content) = extra_dockerfile {
        let mut lines = exclude
            .clone()
            .unwrap_or_else(|| vec![".dockerignore".into()]);
        lines.push(dockerfile.clone());
        extra.push((".dockerignore".into(), lines.join("\n").into_bytes()));
        extra.push((dockerfile.clone(), content));
    }
    let mut patterns = exclude.unwrap_or_default();
    patterns.push(format!("!{dockerfile}"));
    let pm = PatternMatcher::new(&patterns);
    let mut files = Vec::new();
    pm.walk(dir, dir, &mut files)?;
    files.sort();
    files.dedup();

    let mut b = tar::Builder::new(Vec::new());
    b.follow_symlinks(false);
    for rel in files {
        if extra.iter().any(|(n, _)| *n == rel) {
            continue;
        }
        let abs = dir.join(&rel);
        let meta = std::fs::symlink_metadata(&abs)?;
        #[cfg(unix)]
        if std::os::unix::fs::FileTypeExt::is_socket(&meta.file_type()) {
            continue;
        }
        if meta.is_dir() {
            b.append_dir(&rel, &abs)?;
        } else {
            b.append_path_with_name(&abs, &rel).map_err(|e| {
                std::io::Error::other(format!(
                    "Can not read file in context: {}: {e}",
                    abs.display()
                ))
            })?;
        }
    }
    for (name, content) in extra {
        let mut h = tar::Header::new_gnu();
        h.set_size(content.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        b.append_data(&mut h, &name, content.as_slice())?;
    }
    Ok((b.into_inner()?, dockerfile))
}

/// docker-py `api/build.py:process_dockerfile`: a Dockerfile inside the context is sent by
/// its path relative to the context; one outside is read and sent as an extra file.
fn process_dockerfile(dir: &Path, dockerfile: &str) -> std::io::Result<(String, Option<Vec<u8>>)> {
    let given = Path::new(dockerfile);
    let abs = super::common::abspath(&dir.join(given));
    match abs.strip_prefix(dir) {
        Ok(_) if !given.is_absolute() => Ok((dockerfile.to_owned(), None)),
        Ok(rel) => Ok((rel.to_string_lossy().into_owned(), None)),
        Err(_) => {
            let content = std::fs::read(&abs)?;
            let r = super::build::graph::random_bytes::<20>();
            let name = format!(".dockerfile.{}", hex::encode(r).trim_start_matches('0'));
            Ok((name, Some(content)))
        }
    }
}

/// docker-py `utils/build.py:Pattern`.
struct Pattern {
    exclusion: bool,
    dirs: Vec<String>,
    cleaned: String,
    re: Option<regex::Regex>,
}

/// docker-py `split_path`: `/`-separated parts without empty or `.` parts.
fn split_path(p: &str) -> Vec<String> {
    p.split('/')
        .filter(|x| !x.is_empty() && *x != ".")
        .map(str::to_owned)
        .collect()
}

impl Pattern {
    fn new(p: &str) -> Self {
        let (exclusion, p) = match p.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, p),
        };
        let mut dirs = split_path(p.trim());
        let mut i = 0;
        while i < dirs.len() {
            if dirs[i] == ".." {
                dirs.remove(i);
                if i > 0 {
                    dirs.remove(i - 1);
                    i -= 1;
                }
            } else {
                i += 1;
            }
        }
        let cleaned = dirs.join("/");
        // `fnmatch` lower-cases both sides; a pattern the regex crate rejects never matches.
        let re = regex::Regex::new(&fnmatch_translate(&cleaned.to_lowercase())).ok();
        Pattern {
            exclusion,
            dirs,
            cleaned,
            re,
        }
    }

    fn matches(&self, path: &str) -> bool {
        self.re
            .as_ref()
            .is_some_and(|r| r.is_match(&path.to_lowercase()))
    }
}

/// docker-py `utils/fnmatch.py:translate` (`**` spans directories, `*` and `?` do not).
fn fnmatch_translate(pat: &str) -> String {
    let p: Vec<char> = pat.chars().collect();
    let n = p.len();
    let mut i = 0;
    let mut res = String::from("^");
    while i < n {
        let c = p[i];
        i += 1;
        match c {
            '*' => {
                if i < n && p[i] == '*' {
                    i += 1;
                    if i < n && p[i] == '/' {
                        i += 1;
                    }
                    res.push_str(if i >= n { ".*" } else { "(.*/)?" });
                } else {
                    res.push_str("[^/]*");
                }
            }
            '?' => res.push_str("[^/]"),
            '[' => {
                let mut j = i;
                if j < n && p[j] == '!' {
                    j += 1;
                }
                if j < n && p[j] == ']' {
                    j += 1;
                }
                while j < n && p[j] != ']' {
                    j += 1;
                }
                if j >= n {
                    res.push_str("\\[");
                } else {
                    let stuff: Vec<char> = p[i..j].to_vec();
                    i = j + 1;
                    res.push('[');
                    for (k, ch) in stuff.iter().enumerate() {
                        match ch {
                            '!' if k == 0 => res.push('^'),
                            '-' => res.push('-'),
                            c if c.is_ascii_punctuation() => {
                                res.push('\\');
                                res.push(*c);
                            }
                            c => res.push(*c),
                        }
                    }
                    res.push(']');
                }
            }
            c => res.push_str(&regex::escape(&c.to_string())),
        }
    }
    res.push('$');
    res
}

/// docker-py `utils/build.py:PatternMatcher`.
struct PatternMatcher {
    patterns: Vec<Pattern>,
}

impl PatternMatcher {
    fn new(patterns: &[String]) -> Self {
        let mut patterns: Vec<Pattern> = patterns
            .iter()
            .map(|p| Pattern::new(p))
            .filter(|p| !p.dirs.is_empty())
            .collect();
        patterns.push(Pattern::new("!.dockerignore"));
        PatternMatcher { patterns }
    }

    fn matches(&self, filepath: &str) -> bool {
        let mut matched = false;
        let parent = filepath.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        let parent_dirs = split_path(parent);
        for pattern in &self.patterns {
            let mut m = pattern.matches(filepath);
            if !m && !parent.is_empty() && pattern.dirs.len() <= parent_dirs.len() {
                m = pattern.matches(&parent_dirs[..pattern.dirs.len()].join("/"));
            }
            if m {
                matched = !pattern.exclusion;
            }
        }
        matched
    }

    /// `PatternMatcher.walk`: every non-excluded path (files and directories), relative to
    /// `root`. Directories are entered only when they are not symlinks.
    fn walk(&self, root: &Path, dir: &Path, out: &mut Vec<String>) -> std::io::Result<()> {
        for e in std::fs::read_dir(dir)? {
            let e = e?;
            let p = e.path();
            let fpath = p
                .strip_prefix(root)
                .unwrap_or(&p)
                .to_string_lossy()
                .replace('\\', "/");
            let excluded = self.matches(&fpath);
            if !excluded {
                out.push(fpath.clone());
            }
            if e.file_type()?.is_symlink() || !p.is_dir() {
                continue;
            }
            if excluded
                && !self
                    .patterns
                    .iter()
                    .any(|pat| pat.exclusion && pat.cleaned.starts_with(&fpath))
            {
                continue;
            }
            self.walk(root, &p, out)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod review_r8_tests {
    use super::*;

    #[test]
    fn buildkit_argv_matches_cli_build_client() {
        let args: BTreeMap<String, String> = [("A".to_owned(), "1".to_owned())].into();
        let extra = vec!["--ssh".to_owned(), "default".to_owned()];
        let mut cli = CliBuild {
            engine: Engine::Docker,
            path: Path::new("/ctx"),
            dockerfile: "sub/Dockerfile",
            tag: "fn:v1",
            buildargs: &args,
            platform: "linux/arm64",
            target: Some("final"),
            extra_params: &extra,
        };
        assert_eq!(
            cli.argv().join(" "),
            "buildx build -f /ctx/sub/Dockerfile -t fn:v1 --provenance=false --sbom=false --load \
             --platform linux/arm64 --build-arg A=1 --target final --rm --ssh default /ctx"
        );
        // `finch build`: no buildx, no provenance/sbom/--load flags.
        cli.engine = Engine::Finch;
        assert_eq!(
            cli.argv().join(" "),
            "build -f /ctx/sub/Dockerfile -t fn:v1 --platform linux/arm64 --build-arg A=1 \
             --target final --rm --ssh default /ctx"
        );
    }

    /// Review r8 (modes-a) finding: docker-py's `utils.tar` stores a symlink in the build
    /// context as a symlink (`TarFile.gettarinfo` lstat's it). `tar_context` follows it, so a
    /// link to a file outside the context (e.g. a host secret) is sent to the daemon as a
    /// regular file and can be `COPY`'d into an image that is later pushed.
    #[test]
    fn context_symlink_is_not_followed() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let outside = root.path().join("outside-secret");
        std::fs::write(&outside, b"host secret").unwrap();
        let ctx = root.path().join("ctx");
        std::fs::create_dir(&ctx).unwrap();
        std::fs::write(ctx.join("Dockerfile"), b"FROM scratch\nCOPY . /\n").unwrap();
        std::os::unix::fs::symlink(&outside, ctx.join("link")).unwrap();
        let (bytes, _) = tar_context(&ctx, "Dockerfile").unwrap();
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
    fn dockerignore_glob_is_honoured() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        std::fs::write(root.path().join("Dockerfile"), b"FROM scratch\n").unwrap();
        std::fs::write(root.path().join(".dockerignore"), b"*.pem\n").unwrap();
        std::fs::write(root.path().join("key.pem"), b"secret").unwrap();
        let (bytes, _) = tar_context(root.path(), "Dockerfile").unwrap();
        let mut a = tar::Archive::new(std::io::Cursor::new(bytes));
        let names: Vec<String> = a
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(!names.contains(&"key.pem".to_owned()), "{names:?}");
    }

    fn names(ctx: &Path, dockerfile: &str) -> (Vec<(String, tar::EntryType)>, String) {
        let (bytes, df) = tar_context(ctx, dockerfile).unwrap();
        let mut a = tar::Archive::new(std::io::Cursor::new(bytes));
        let v = a
            .entries()
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (
                    e.path().unwrap().to_string_lossy().into_owned(),
                    e.header().entry_type(),
                )
            })
            .collect();
        (v, df)
    }

    /// H1: a symlinked directory pointing outside the context is stored as a symlink and
    /// never descended into, so the files under it never reach the daemon.
    #[test]
    fn context_symlinked_dir_outside_is_not_entered() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let outside = root.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("credentials"), b"host secret").unwrap();
        let ctx = root.path().join("ctx");
        std::fs::create_dir(&ctx).unwrap();
        std::fs::write(ctx.join("Dockerfile"), b"FROM scratch\n").unwrap();
        std::os::unix::fs::symlink(&outside, ctx.join("aws")).unwrap();
        let (v, _) = names(&ctx, "Dockerfile");
        assert_eq!(
            v,
            vec![
                ("Dockerfile".to_owned(), tar::EntryType::Regular),
                ("aws".to_owned(), tar::EntryType::Symlink),
            ]
        );
    }

    /// M1: docker-py's pattern language: `**`, `!` re-inclusion, `?`, classes, case-folding,
    /// a directory exclusion with a re-included child, and the Dockerfile always sent.
    #[test]
    fn dockerignore_pattern_language() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let d = root.path();
        for f in [
            "Dockerfile",
            "app.py",
            "a/.env",
            "a/b/.env",
            "KEY.PEM",
            "keep.pem",
            "x1.txt",
            "xy.txt",
            "docs/a.md",
            "docs/keep.md",
            "build/out",
            "c/d/e.log",
        ] {
            let p = d.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"x").unwrap();
        }
        std::fs::write(
            d.join(".dockerignore"),
            b"# comment\n**/.env\n*.pem\n!keep.pem\nx?.txt\n[d]ocs\n!docs/keep.md\n./build/\nc\nDockerfile\n",
        )
        .unwrap();
        let (v, _) = names(d, "Dockerfile");
        let got: Vec<&str> = v.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            got,
            vec![
                ".dockerignore",
                "Dockerfile",
                "a",
                "a/b",
                "app.py",
                "docs/keep.md",
                "keep.pem"
            ]
        );
    }

    /// docker-py `process_dockerfile`: a Dockerfile outside the context is sent as
    /// `.dockerfile.<hex>` with a generated `.dockerignore` naming it.
    #[test]
    fn dockerfile_outside_context_is_an_extra_file() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let ctx = root.path().join("ctx");
        std::fs::create_dir(&ctx).unwrap();
        std::fs::write(ctx.join("app.py"), b"x").unwrap();
        std::fs::write(ctx.join(".dockerignore"), b"*.md\n").unwrap();
        std::fs::write(root.path().join("Dockerfile"), b"FROM scratch\n").unwrap();
        let (bytes, df) = tar_context(&ctx, "../Dockerfile").unwrap();
        assert!(df.starts_with(".dockerfile."), "{df}");
        let mut a = tar::Archive::new(std::io::Cursor::new(bytes));
        let mut got = Vec::new();
        for e in a.entries().unwrap() {
            let mut e = e.unwrap();
            let mut body = String::new();
            std::io::Read::read_to_string(&mut e, &mut body).unwrap();
            got.push((e.path().unwrap().to_string_lossy().into_owned(), body));
        }
        assert_eq!(got[0], ("app.py".to_owned(), "x".to_owned()));
        assert_eq!(got[1], (".dockerignore".to_owned(), format!("*.md\n{df}")));
        assert_eq!(got[2], (df.clone(), "FROM scratch\n".to_owned()));
        assert_eq!(got.len(), 3);
    }
}
