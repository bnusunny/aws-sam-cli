//! UV-based dependency packager. Upstream: `workflows/python_uv/{packager,utils,exceptions}.py`.

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

use regex::Regex;
use tracing::{debug, info, warn};

use crate::runtimes::Architecture;
use crate::utils::{abspath, which};
use crate::workflows::nodejs_npm_esbuild::py_repr;
use crate::workflows::python_pip::packager::normalize_name;

/// The python_uv exceptions (`MissingUvError`, `UvInstallationError`, `UvBuildError`,
/// `LockFileError`), plus `Other` for any other exception upstream wraps by its `str()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UvError {
    MissingUv,
    Installation(String),
    Build(String),
    LockFile(String),
    Other(String),
}

impl fmt::Display for UvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingUv => f.write_str(
                "uv executable not found in PATH. Please install uv: https://docs.astral.sh/uv/getting-started/installation/",
            ),
            Self::Installation(r) => write!(f, "Failed to install dependencies using uv: {r}"),
            Self::Build(r) => write!(f, "UV package build failed: {r}"),
            Self::LockFile(r) => write!(f, "Lock file operation failed: {r}"),
            Self::Other(m) => f.write_str(m),
        }
    }
}

/// `(returncode, stdout, stderr)` of a finished command.
pub type Output = (i32, String, String);

/// Upstream `OSUtils.run_subprocess` + `SubprocessUv.run_uv_command`: the process boundary, so
/// tests can script uv's answers.
pub trait UvExec: Send + Sync {
    /// `uv <args>` in `cwd`, with `env_remove` dropped from the inherited environment.
    fn run_uv(&self, args: &[String], cwd: Option<&Path>, env_remove: &[&str]) -> Output;
    /// Any other command (the target Python's compileall).
    fn run(&self, cmd: &[String]) -> Output;
}

/// `OSUtils.run_subprocess`: never raises; a failure to start is `(1, "", str(e))`.
fn run_subprocess(cmd: &[String], cwd: Option<&Path>, env_remove: &[&str]) -> Output {
    let Some((exe, args)) = cmd.split_first() else {
        return (1, String::new(), "empty command".into());
    };
    let mut c = Command::new(exe);
    c.args(args);
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    for k in env_remove {
        c.env_remove(k);
    }
    match c.output() {
        Ok(o) => (
            o.status.code().unwrap_or(1),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        ),
        Err(e) => (1, String::new(), e.to_string()),
    }
}

/// `SubprocessUv`
#[derive(Debug)]
pub struct SubprocessUv {
    pub uv_executable: PathBuf,
    warnings_seen: Mutex<BTreeSet<String>>,
}

impl SubprocessUv {
    /// `shutil.which("uv")`, or `MissingUvError`.
    pub fn new() -> Result<Self, UvError> {
        let exe = which("uv", &[])
            .into_iter()
            .next()
            .ok_or(UvError::MissingUv)?;
        Ok(Self {
            uv_executable: exe,
            warnings_seen: Mutex::new(BTreeSet::new()),
        })
    }

    /// Log each `warning:` block uv prints, once per build.
    fn log_warnings(&self, stderr: &str) {
        let mut blocks: Vec<Vec<&str>> = Vec::new();
        let mut open = false;
        for line in stderr.lines() {
            if line.starts_with("warning:") {
                blocks.push(vec![line]);
                open = true;
            } else if open && (line.starts_with(' ') || line.starts_with('\t')) {
                blocks.last_mut().expect("open block").push(line);
            } else {
                open = false;
            }
        }
        let mut seen = self.warnings_seen.lock().expect("warnings lock");
        for b in blocks {
            let message = b.join("\n");
            if seen.insert(message.clone()) {
                warn!("uv {message}");
            }
        }
    }
}

impl UvExec for SubprocessUv {
    fn run_uv(&self, args: &[String], cwd: Option<&Path>, env_remove: &[&str]) -> Output {
        let mut cmd = vec![self.uv_executable.display().to_string()];
        cmd.extend(args.iter().cloned());
        debug!("Executing UV command: {}", cmd.join(" "));
        let out = run_subprocess(&cmd, cwd, env_remove);
        debug!("UV command return code: {}", out.0);
        self.log_warnings(&out.2);
        out
    }
    fn run(&self, cmd: &[String]) -> Output {
        run_subprocess(cmd, None, &[])
    }
}

/// `UvConfig`, reduced to the fields a build can set: the dependency selection from the build
/// options, bytecode compilation, and the cache dir the builder may substitute.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UvConfig {
    pub cache_dir: Option<String>,
    pub compile_bytecode: bool,
    pub groups: Vec<String>,
    pub extras: Vec<String>,
    pub all_extras: bool,
    pub prune: Vec<String>,
}

impl UvConfig {
    pub fn to_export_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        for g in &self.groups {
            args.extend(["--group".to_string(), g.clone()]);
        }
        for e in &self.extras {
            args.extend(["--extra".to_string(), e.clone()]);
        }
        if self.all_extras {
            args.push("--all-extras".into());
        }
        for p in &self.prune {
            args.extend(["--prune".to_string(), p.clone()]);
        }
        args
    }

    pub fn cache_args(&self) -> Vec<String> {
        match &self.cache_dir {
            Some(d) if !d.is_empty() => vec!["--cache-dir".into(), d.clone()],
            _ => vec![],
        }
    }

    /// `to_uv_args`: upstream's index/prerelease/resolution/hash options are never set by a
    /// build, so only the cache options remain.
    pub fn to_uv_args(&self) -> Vec<String> {
        self.cache_args()
    }
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn path_str(p: &Path) -> String {
    p.display().to_string()
}

/// Python's `int()` error text.
fn py_int(s: &str) -> Result<i64, UvError> {
    s.trim().parse::<i64>().map_err(|_| {
        UvError::Other(format!(
            "invalid literal for int() with base 10: {}",
            crate::utils::py_str_repr(s)
        ))
    })
}

/// `UvRunner`
pub struct UvRunner<'a> {
    pub uv: &'a dyn UvExec,
}

impl UvRunner<'_> {
    /// `SubprocessUv.get_uv_version`: the second word of `uv --version`.
    pub fn uv_version(&self) -> Option<String> {
        let (rc, out, _) = self.uv.run_uv(&s(&["--version"]), None, &[]);
        if rc == 0 && !out.is_empty() {
            return out.split_whitespace().nth(1).map(str::to_string);
        }
        None
    }

    /// `uv cache dir`, asked from the project directory (it may set its own in `[tool.uv]`).
    pub fn cache_dir(&self, cwd: Option<&Path>) -> Option<String> {
        let (rc, out, _) = self.uv.run_uv(&s(&["cache", "dir"]), cwd, &[]);
        if rc != 0 || out.is_empty() {
            return None;
        }
        Some(out.trim().to_string())
    }

    /// `SubprocessUv.find_python`: an installed interpreter for the version, no downloads.
    pub fn find_python(&self, python_version: &str) -> Option<String> {
        let (rc, out, err) = self.uv.run_uv(
            &s(&[
                "python",
                "find",
                "--no-project",
                "--no-python-downloads",
                python_version,
            ]),
            None,
            &[],
        );
        if rc == 0 && !out.is_empty() {
            return Some(out.trim().to_string());
        }
        let diagnostic = [err.trim(), out.trim()]
            .into_iter()
            .find(|d| !d.is_empty())
            .unwrap_or("no diagnostic output");
        warn!(
            "Could not locate target Python {python_version} via uv (exit code {rc}): {diagnostic}"
        );
        None
    }

    #[allow(clippy::too_many_arguments)]
    pub fn install_requirements(
        &self,
        requirements_path: &Path,
        target_dir: &Path,
        config: &UvConfig,
        python_version: Option<&str>,
        platform: Option<&str>,
        architecture: Option<&str>,
        cwd: Option<&Path>,
    ) -> Result<(), UvError> {
        let target_dir = abspath(target_dir);
        let mut args = s(&["pip", "install", "-r"]);
        args.push(path_str(&abspath(requirements_path)));
        args.push("--target".into());
        args.push(path_str(&target_dir));
        let python_version = python_version.filter(|v| !v.is_empty());
        let mut target_python = None;
        if config.compile_bytecode {
            match python_version {
                Some(v) => target_python = self.find_python(v),
                None => {
                    warn!("Target Python version is unavailable; skipping bytecode compilation")
                }
            }
        }
        args.extend(config.to_uv_args());
        if let Some(v) = python_version {
            args.extend(["--python-version".to_string(), v.to_string()]);
            if let Some(tp) = &target_python {
                args.extend(["--python".to_string(), tp.clone()]);
            }
        }
        args.push("--no-compile-bytecode".into());
        if let (Some("linux"), Some(arch)) = (platform, architecture) {
            let target_arch = match Architecture::parse(arch) {
                Some(Architecture::X86_64) => Some("x86_64"),
                Some(Architecture::Arm64) => Some("aarch64"),
                None => None,
            };
            if let Some(target_arch) = target_arch {
                let python_platform = match python_version {
                    Some(v) => {
                        let parts = v
                            .split('.')
                            .take(2)
                            .map(py_int)
                            .collect::<Result<Vec<_>, _>>()?;
                        let manylinux = if parts >= vec![3, 12] { "2_34" } else { "2_17" };
                        format!("{target_arch}-manylinux_{manylinux}")
                    }
                    None => format!("{target_arch}-unknown-linux-gnu"),
                };
                args.extend(["--python-platform".to_string(), python_platform]);
            }
        }
        // uv rejects --no-compile-bytecode together with UV_COMPILE_BYTECODE.
        let (rc, out, err) = self.uv.run_uv(&args, cwd, &["UV_COMPILE_BYTECODE"]);
        if rc != 0 {
            return Err(UvError::Installation(format!(
                "UV pip install failed: {err}"
            )));
        }
        debug!("UV pip install completed successfully: {out}");
        if let Some(tp) = target_python {
            self.compile_bytecode(&tp, &target_dir);
        }
        Ok(())
    }

    /// Unchecked-hash bytecode with the target interpreter; a failure only warns.
    fn compile_bytecode(&self, python: &str, target_dir: &Path) {
        let mut cmd = s(&[
            python,
            "-m",
            "compileall",
            "-f",
            "-q",
            "--invalidation-mode",
            "unchecked-hash",
        ]);
        cmd.push(path_str(target_dir));
        let (rc, out, err) = self.uv.run(&cmd);
        if rc != 0 {
            let diagnostic = [err.trim(), out.trim()]
                .into_iter()
                .find(|d| !d.is_empty())
                .unwrap_or("no diagnostic output");
            warn!("Could not compile unchecked-hash bytecode with target Python (exit code {rc}): {diagnostic}");
        }
    }
}

/// Read a TOML file. `Err(None)` when it does not exist; `Err(Some(msg))` for any other read or
/// decode failure (upstream's `OSError`/`ValueError`).
/// shortcut: the decode message is the `toml` crate's, not tomllib's; it only reaches users
/// through a malformed uv.lock, which uv itself would reject first in practice.
pub fn load_toml(path: &Path) -> Result<toml::Table, Option<String>> {
    let text = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(None),
        Err(e) => return Err(Some(e.to_string())),
    };
    let text = String::from_utf8(text).map_err(|e| Some(e.to_string()))?;
    text.parse::<toml::Table>().map_err(|e| Some(e.to_string()))
}

/// The keys of `[options.exclude-newer-package]` in file order, as Python's dict keeps them
/// (`toml::Table` is sorted); falls back to sorted order if the file cannot be re-read.
fn file_order(lock_path: &Path, packages: &toml::Table) -> Vec<String> {
    let doc = std::fs::read_to_string(lock_path)
        .ok()
        .and_then(|t| t.parse::<toml_edit::DocumentMut>().ok());
    let ordered: Option<Vec<String>> = doc.as_ref().and_then(|d| {
        let t = d.get("options")?.get("exclude-newer-package")?;
        let keys: Vec<String> = match t {
            toml_edit::Item::Table(t) => t.iter().map(|(k, _)| k.to_string()).collect(),
            toml_edit::Item::Value(toml_edit::Value::InlineTable(t)) => {
                t.iter().map(|(k, _)| k.to_string()).collect()
            }
            _ => return None,
        };
        Some(keys)
    });
    ordered
        .filter(|k| k.len() == packages.len() && k.iter().all(|k| packages.contains_key(k)))
        .unwrap_or_else(|| packages.keys().cloned().collect())
}

/// Python `str()` of a TOML value, for values passed on uv's command line.
fn toml_str(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => s.clone(),
        toml::Value::Boolean(true) => "True".into(),
        toml::Value::Boolean(false) => "False".into(),
        other => serde_json::to_value(other)
            .map(|j| py_repr(&j))
            .unwrap_or_else(|_| other.to_string()),
    }
}

fn workspace_version_supported(version: Option<&str>) -> bool {
    static RELEASE: OnceLock<Regex> = OnceLock::new();
    let re = RELEASE.get_or_init(|| Regex::new(r"^[0-9]+\.[0-9]+\.[0-9]+$").expect("regex"));
    match version {
        Some(v) if re.is_match(v) => {
            let parts: Vec<u64> = v.split('.').filter_map(|p| p.parse().ok()).collect();
            parts >= vec![0, 9, 9]
        }
        // Unknown or prerelease versions: probe the command.
        _ => true,
    }
}

/// `_can_create_dir`: the path is a writable directory, or its nearest existing ancestor is.
/// shortcut: writability is probed by creating (and dropping) a temp file instead of
/// `os.access(W_OK)`, which needs libc; equivalent for every case but ACL-less root.
pub fn can_create_dir(path: &Path) -> bool {
    let mut p = path.to_path_buf();
    while !p.exists() {
        match p.parent() {
            Some(parent) if parent != p && !parent.as_os_str().is_empty() => {
                p = parent.to_path_buf()
            }
            _ => return false,
        }
    }
    p.is_dir() && tempfile::tempfile_in(&p).is_ok()
}

/// `_is_requirements_file`
pub fn is_requirements_file(name: &str) -> bool {
    name == "requirements.txt"
        || (name.starts_with("requirements-")
            && name.ends_with(".txt")
            && name.len() > "requirements-.txt".len())
}

/// `PythonUvDependencyBuilder`
pub struct PythonUvDependencyBuilder<'a> {
    pub runner: UvRunner<'a>,
    pub runtime: Option<String>,
}

impl PythonUvDependencyBuilder<'_> {
    pub fn build_dependencies(
        &self,
        artifacts_dir: &Path,
        scratch_dir: &Path,
        manifest_path: &Path,
        architecture: &str,
        config: &UvConfig,
    ) -> Result<(), UvError> {
        info!("Building Python dependencies using UV");
        info!("Manifest file: {}", manifest_path.display());
        info!("Target architecture: {architecture}");
        info!("Using scratch directory: {}", scratch_dir.display());
        let manifest_dir = manifest_path.parent().unwrap_or(Path::new(""));
        let config = self.with_writable_cache(config, scratch_dir, manifest_dir);
        let python_version = self.extract_python_version()?;
        let manifest_name = manifest_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let result = if manifest_name == "pyproject.toml" {
            self.handle_pyproject_build(
                manifest_path,
                artifacts_dir,
                scratch_dir,
                &python_version,
                architecture,
                &config,
            )
        } else if is_requirements_file(&manifest_name) {
            self.build_from_requirements(
                manifest_path,
                artifacts_dir,
                &python_version,
                architecture,
                &config,
            )
        } else {
            Err(UvError::Build(format!(
                "Unsupported manifest file: {manifest_name}"
            )))
        };
        if let Err(e) = &result {
            tracing::error!("Failed to build dependencies: {e}");
        }
        result
    }

    fn with_writable_cache(
        &self,
        config: &UvConfig,
        scratch_dir: &Path,
        project_dir: &Path,
    ) -> UvConfig {
        if config.cache_dir.as_deref().is_some_and(|d| !d.is_empty()) {
            return config.clone();
        }
        let Some(cache_dir) = self.runner.cache_dir(Some(project_dir)) else {
            return config.clone();
        };
        if can_create_dir(Path::new(&cache_dir)) {
            return config.clone();
        }
        let fallback = path_str(&abspath(&scratch_dir.join("uv-cache")));
        warn!("UV cache directory {cache_dir} is not writable, using {fallback} for this build");
        UvConfig {
            cache_dir: Some(fallback),
            ..config.clone()
        }
    }

    /// `_extract_python_version`: `python3.12` -> `3.12`.
    pub fn extract_python_version(&self) -> Result<String, UvError> {
        match self.runtime.as_deref() {
            None | Some("") => Err(UvError::Build(
                "Runtime is required but was not provided".into(),
            )),
            Some(r) if r.starts_with("python") => Ok(r.replace("python", "")),
            Some(r) => Ok(r.to_string()),
        }
    }

    fn handle_pyproject_build(
        &self,
        manifest_path: &Path,
        target_dir: &Path,
        scratch_dir: &Path,
        python_version: &str,
        architecture: &str,
        config: &UvConfig,
    ) -> Result<(), UvError> {
        let project_dir = manifest_path.parent().unwrap_or(Path::new(""));
        let workspace_dir = self.resolve_workspace_dir(project_dir)?;
        let lock = workspace_dir.join("uv.lock");
        if lock.exists() {
            info!(
                "Found uv.lock at {} - using lock-based build for precise dependencies",
                lock.display()
            );
            self.build_from_lock_file(
                &lock,
                target_dir,
                scratch_dir,
                python_version,
                architecture,
                config,
                project_dir,
                &workspace_dir,
            )
        } else {
            self.build_from_pyproject(
                manifest_path,
                target_dir,
                scratch_dir,
                python_version,
                architecture,
                config,
                &workspace_dir,
            )
        }
    }

    /// `_resolve_workspace_dir`: `uv workspace dir`, falling back to the project only for a uv
    /// without that command; any other failure stops the build.
    pub fn resolve_workspace_dir(&self, project_dir: &Path) -> Result<PathBuf, UvError> {
        if !workspace_version_supported(self.runner.uv_version().as_deref()) {
            log_workspace_fallback(project_dir);
            return Ok(project_dir.to_path_buf());
        }
        let (rc, out, err) =
            self.runner
                .uv
                .run_uv(&s(&["workspace", "dir"]), Some(project_dir), &[]);
        let dir = if rc == 0 { out.trim() } else { "" };
        if !dir.is_empty() {
            return Ok(PathBuf::from(dir));
        }
        if rc != 0 && err.contains("unrecognized subcommand 'workspace'") {
            log_workspace_fallback(project_dir);
            return Ok(project_dir.to_path_buf());
        }
        let reason = match err.trim() {
            "" => format!("uv workspace dir returned no workspace path (exit code {rc})"),
            e => e.to_string(),
        };
        Err(UvError::Build(format!(
            "Could not determine the UV workspace root for {}: {reason}",
            project_dir.display()
        )))
    }

    /// `_lock_export_options`: replay the resolver settings recorded in the lock.
    pub fn lock_export_options(lock_path: &Path) -> Result<Vec<String>, UvError> {
        let mut options = match load_toml(lock_path) {
            Ok(t) => match t.get("options") {
                Some(toml::Value::Table(o)) => o.clone(),
                Some(other) => {
                    return Err(UvError::Other(format!(
                        "'{}' object has no attribute 'get'",
                        other.type_str()
                    )))
                }
                None => toml::Table::new(),
            },
            Err(None) => return Ok(vec![]),
            Err(Some(e)) => return Err(UvError::Other(e)),
        };
        // Relative cutoffs also store a placeholder date for backwards compatibility.
        if let Some(span) = options.get("exclude-newer-span").cloned() {
            options.insert("exclude-newer".into(), span);
        }
        let mut args = Vec::new();
        for (option, flag) in [
            ("resolution-mode", "--resolution"),
            ("prerelease-mode", "--prerelease"),
            ("fork-strategy", "--fork-strategy"),
            ("exclude-newer", "--exclude-newer"),
        ] {
            if let Some(v) = options.get(option) {
                args.extend([flag.to_string(), toml_str(v)]);
            }
        }
        if let Some(toml::Value::Table(packages)) = options.get("exclude-newer-package") {
            for package in file_order(lock_path, packages) {
                let cutoff = &packages[&package];
                let value = match cutoff {
                    // uv only accepts the lowercase TOML spelling for an opt-out.
                    toml::Value::Boolean(false) => "false".to_string(),
                    toml::Value::Table(t) => t
                        .get("span")
                        .or_else(|| t.get("timestamp"))
                        .map(toml_str)
                        .ok_or_else(|| UvError::Other("'timestamp'".into()))?,
                    other => toml_str(other),
                };
                args.extend([
                    "--exclude-newer-package".to_string(),
                    format!("{package}={value}"),
                ]);
            }
        }
        Ok(args)
    }

    /// `_check_prune_names`: `uv export --prune` silently ignores names missing from the lock.
    pub fn check_prune_names(lock_path: &Path, prune: &[String]) -> Result<(), UvError> {
        if prune.is_empty() {
            return Ok(());
        }
        let lock = match load_toml(lock_path) {
            Ok(t) => t,
            Err(None) => return Ok(()),
            Err(Some(e)) => return Err(UvError::Other(e)),
        };
        let locked: BTreeSet<&str> = match lock.get("package") {
            Some(toml::Value::Array(pkgs)) => pkgs
                .iter()
                .filter_map(|p| p.as_table())
                .filter_map(|p| p.get("name").and_then(|n| n.as_str()))
                .collect(),
            _ => BTreeSet::new(),
        };
        let missing: Vec<&str> = prune
            .iter()
            .filter(|n| !locked.contains(normalize_name(n).as_str()))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            return Err(UvError::LockFile(format!(
                "Build option uv_prune names packages not in {}: {}",
                lock_path.display(),
                missing.join(", ")
            )));
        }
        Ok(())
    }

    /// `_build_from_lock_file`: `uv export --locked` from the project, install from the workspace root.
    #[allow(clippy::too_many_arguments)]
    pub fn build_from_lock_file(
        &self,
        lock_path: &Path,
        target_dir: &Path,
        scratch_dir: &Path,
        python_version: &str,
        architecture: &str,
        config: &UvConfig,
        project_dir: &Path,
        workspace_dir: &Path,
    ) -> Result<(), UvError> {
        info!("Building from UV lock file");
        let inner = || -> Result<(), UvError> {
            Self::check_prune_names(lock_path, &config.prune)?;
            let temp_requirements = abspath(&scratch_dir.join("lock_requirements.txt"));
            let mut args = s(&[
                "export",
                "--locked",
                "--format",
                "requirements.txt",
                "--no-emit-project",
                "--no-default-groups",
                "--no-editable",
                "--output-file",
            ]);
            args.push(path_str(&temp_requirements));
            args.extend(["--python".to_string(), python_version.to_string()]);
            args.extend(config.to_export_args());
            args.extend(Self::lock_export_options(lock_path)?);
            args.extend(config.cache_args());
            let (rc, _, err) = self.runner.uv.run_uv(&args, Some(project_dir), &[]);
            if rc != 0 {
                return Err(UvError::LockFile(format!(
                    "Failed to export lock file: {err}"
                )));
            }
            self.runner.install_requirements(
                &temp_requirements,
                target_dir,
                config,
                Some(python_version),
                Some("linux"),
                Some(architecture),
                Some(workspace_dir),
            )
        };
        inner().map_err(|e| match e {
            e @ UvError::LockFile(_) => e,
            other => UvError::LockFile(other.to_string()),
        })
    }

    /// `_build_from_pyproject`: `uv lock` (writes `uv.lock` beside the manifest), then the lock build.
    #[allow(clippy::too_many_arguments)]
    fn build_from_pyproject(
        &self,
        pyproject_path: &Path,
        target_dir: &Path,
        scratch_dir: &Path,
        python_version: &str,
        architecture: &str,
        config: &UvConfig,
        workspace_dir: &Path,
    ) -> Result<(), UvError> {
        info!("Building from pyproject.toml using UV lock and export");
        let project_dir = pyproject_path.parent().unwrap_or(Path::new(""));
        let inner = || -> Result<(), UvError> {
            let mut args = s(&["lock", "--no-progress"]);
            if !python_version.is_empty() {
                args.extend(["--python".to_string(), python_version.to_string()]);
            }
            args.extend(config.cache_args());
            let (rc, _, err) = self.runner.uv.run_uv(&args, Some(project_dir), &[]);
            if rc != 0 {
                return Err(UvError::Build(format!("UV lock failed: {err}")));
            }
            self.build_from_lock_file(
                &workspace_dir.join("uv.lock"),
                target_dir,
                scratch_dir,
                python_version,
                architecture,
                config,
                project_dir,
                workspace_dir,
            )
        };
        inner().map_err(|e| UvError::Build(format!("Failed to build from pyproject.toml: {e}")))
    }

    fn build_from_requirements(
        &self,
        requirements_path: &Path,
        target_dir: &Path,
        python_version: &str,
        architecture: &str,
        config: &UvConfig,
    ) -> Result<(), UvError> {
        info!("Building from requirements file");
        let requirements_path = abspath(requirements_path);
        self.runner
            .install_requirements(
                &requirements_path,
                target_dir,
                config,
                Some(python_version),
                Some("linux"),
                Some(architecture),
                requirements_path.parent(),
            )
            .map_err(|e| UvError::Build(format!("Failed to build from requirements: {e}")))
    }
}

/// `_log_workspace_fallback`: a warning hint when an ancestor declares `[tool.uv.workspace]`.
fn log_workspace_fallback(project_dir: &Path) {
    debug!(
        "This UV build does not support `uv workspace dir` (requires uv >= 0.9.9); falling back to project directory {}.",
        project_dir.display()
    );
    let mut dir = abspath(project_dir);
    loop {
        let manifest = dir.join("pyproject.toml");
        match load_toml(&manifest) {
            Ok(t) => {
                let is_table = t
                    .get("tool")
                    .and_then(|v| v.as_table())
                    .and_then(|v| v.get("uv"))
                    .and_then(|v| v.as_table())
                    .and_then(|v| v.get("workspace"))
                    .is_some_and(|w| w.is_table());
                if is_table {
                    warn!(
                        "UV does not support `uv workspace dir` (requires uv >= 0.9.9), and workspace configuration was found in {}. Falling back to project directory {}. If this project is a member of that workspace, upgrade uv. Workspace members and exclusions have not been evaluated.",
                        manifest.display(),
                        project_dir.display()
                    );
                    return;
                }
            }
            Err(None) => {}
            Err(Some(e)) => debug!(
                "Could not inspect workspace configuration in {}: {e}",
                manifest.display()
            ),
        }
        match dir.parent() {
            Some(p) if p != dir => dir = p.to_path_buf(),
            _ => return,
        }
    }
}

/// `detect_uv_manifest`: a uv project's pyproject.toml, else requirements(-prod).txt, else any
/// pyproject.toml.
pub fn detect_uv_manifest(source_dir: &Path) -> Option<PathBuf> {
    let pyproject = source_dir.join("pyproject.toml");
    let has_pyproject = pyproject.is_file();
    if has_pyproject && is_uv_project(source_dir, &pyproject) {
        return Some(pyproject);
    }
    for name in ["requirements.txt", "requirements-prod.txt"] {
        let p = source_dir.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    has_pyproject.then_some(pyproject)
}

/// Python truthiness of a TOML value.
fn toml_truthy(v: &toml::Value) -> bool {
    match v {
        toml::Value::String(s) => !s.is_empty(),
        toml::Value::Integer(i) => *i != 0,
        toml::Value::Float(f) => *f != 0.0,
        toml::Value::Boolean(b) => *b,
        toml::Value::Datetime(_) => true,
        toml::Value::Array(a) => !a.is_empty(),
        toml::Value::Table(t) => !t.is_empty(),
    }
}

fn is_uv_project(source_dir: &Path, pyproject: &Path) -> bool {
    if source_dir.join("uv.lock").is_file() {
        return true;
    }
    match load_toml(pyproject) {
        Ok(t) => match t.get("project") {
            Some(toml::Value::Table(project)) => {
                project.get("dependencies").is_some_and(toml_truthy)
            }
            _ => false,
        },
        Err(e) => {
            debug!("Could not read {}: {e:?}", pyproject.display());
            false
        }
    }
}

/// `PythonUvWorkflow._project_name`: `[project].name`, or None.
pub fn project_name(pyproject: &Path) -> Option<String> {
    let t = load_toml(pyproject).ok()?;
    t.get("project")?
        .as_table()?
        .get("name")?
        .as_str()
        .map(str::to_string)
}

#[cfg(test)]
#[path = "packager_tests.rs"]
mod tests;
