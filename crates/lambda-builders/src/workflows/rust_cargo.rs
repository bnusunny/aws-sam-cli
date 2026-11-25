//! `rust_cargo` workflow (`RustCargoLambdaBuilder`). Upstream:
//! `workflows/rust_cargo/{workflow,actions,cargo_lambda,exceptions}.py`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tracing::{debug, info, warn};

use crate::actions::{Action, Purpose};
use crate::error::{ActionError, LambdaBuilderError};
use crate::runtimes::Architecture;
use crate::utils::{copy2, listdir, realpath, which};
use crate::workflow::{
    build_mode, BinaryChecker, BuildDirectory, BuildInSourceSupport, BuildParams, PathResolver,
    RuntimeValidator, Workflow, WorkflowInfo,
};

use super::custom_make::run_streaming;
use super::go_modules::resolved_binary;

pub static INFO: WorkflowInfo = WorkflowInfo {
    name: "RustCargoLambdaBuilder",
    language: "rust",
    dependency_manager: Some("cargo"),
    application_framework: None,
    build_in_source_support: BuildInSourceSupport::ExclusivelySupported,
    default_build_dir: BuildDirectory::Source,
};

pub const SUPPORTED_MANIFESTS: &[&str] = &["Cargo.toml"];

/// `CargoLambdaExecutionException`
fn cargo_lambda_failed(message: impl std::fmt::Display) -> String {
    format!("Cargo Lambda failed: {message}")
}

const INSTALL_HINT: &str = "Cannot find Cargo Lambda. Cargo Lambda must be installed on the host machine to use this feature. Follow the gettings started guide to learn how to install it: https://www.cargo-lambda.info/guide/getting-started.html";

/// `resolve_workspace_layout`'s answer; either part is `None` when it cannot be resolved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceLayout {
    pub target_directory: Option<String>,
    pub binary_name: Option<String>,
}

/// `SubprocessCargoLambda`: runs `cargo lambda` and caches `cargo metadata` per source dir.
#[derive(Debug, Default)]
pub struct SubprocessCargoLambda {
    layout_cache: Mutex<HashMap<PathBuf, WorkspaceLayout>>,
}

impl SubprocessCargoLambda {
    /// `check_cargo_lambda_installation` (upstream passes no search paths).
    pub fn check_cargo_lambda_installation(&self) -> Result<PathBuf, ActionError> {
        debug!("checking for cargo-lambda");
        let binaries = which("cargo-lambda", &[]);
        debug!("potential cargo-lambda binaries: {binaries:?}");
        binaries
            .into_iter()
            .next()
            .ok_or_else(|| ActionError::Failed(cargo_lambda_failed(INSTALL_HINT)))
    }

    /// `cargo metadata --no-deps --format-version 1` in `source_dir`: the shared target dir and
    /// the sole `bin` target of the package whose manifest is in `source_dir`.
    pub fn resolve_workspace_layout(&self, cargo: &Path, source_dir: &Path) -> WorkspaceLayout {
        let mut cache = self.layout_cache.lock().expect("layout cache");
        if let Some(l) = cache.get(source_dir) {
            return l.clone();
        }
        let mut layout = WorkspaceLayout::default();
        debug!(
            "Resolving cargo workspace layout: {} metadata --no-deps --format-version 1",
            cargo.display()
        );
        match Command::new(cargo)
            .args(["metadata", "--no-deps", "--format-version", "1"])
            .current_dir(source_dir)
            .output()
        {
            Ok(out) if out.status.success() => match serde_json::from_slice::<Value>(&out.stdout) {
                Ok(metadata) => {
                    layout.target_directory = metadata
                        .get("target_directory")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    layout.binary_name = find_binary_name(&metadata, source_dir);
                    warn_on_colliding_binaries(&metadata);
                }
                Err(e) => {
                    debug!("Could not run cargo metadata, falling back to previous behavior: {e}")
                }
            },
            Ok(out) => debug!(
                "Could not resolve cargo workspace layout, falling back to previous behavior: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            Err(e) => {
                debug!("Could not run cargo metadata, falling back to previous behavior: {e}")
            }
        }
        cache.insert(source_dir.to_path_buf(), layout.clone());
        layout
    }

    /// `SubprocessCargoLambda.run`: stdout lines are logged at INFO; a non-zero exit is
    /// `Cargo Lambda failed: <stderr>`.
    pub fn run(&self, command: &[String], cwd: &Path) -> Result<String, ActionError> {
        self.check_cargo_lambda_installation()?;
        debug!("Executing cargo-lambda: {}", command.join(" "));
        let mut cmd = Command::new(&command[0]);
        cmd.args(&command[1..]).current_dir(cwd);
        // Upstream sets RUST_LOG=debug (process-wide) when its own logger is at DEBUG.
        if tracing::enabled!(tracing::Level::DEBUG) && std::env::var_os("RUST_LOG").is_none() {
            cmd.env("RUST_LOG", "debug");
            debug!("RUST_LOG environment variable set to `debug`");
        }
        if std::env::var_os("CARGO_TARGET_DIR").is_none_or(|v| v.is_empty()) {
            // Every build shares the workspace's target dir; an explicit CARGO_TARGET_DIR wins.
            let target = self
                .resolve_workspace_layout(Path::new(&command[0]), cwd)
                .target_directory;
            cmd.env("CARGO_TARGET_DIR", target.as_deref().unwrap_or("target"));
        }
        let (status, stdout, stderr) = run_streaming(&mut cmd, |line| {
            info!("{}", String::from_utf8_lossy(line).trim());
        })
        .map_err(|e| ActionError::Unknown(e.to_string()))?;
        if !status.success() {
            return Err(ActionError::Failed(cargo_lambda_failed(
                String::from_utf8_lossy(&stderr).trim(),
            )));
        }
        Ok(stdout)
    }
}

/// `_find_binary_name`: compare symlink-resolved manifest paths; exactly one `bin` target or none.
fn find_binary_name(metadata: &Value, source_dir: &Path) -> Option<String> {
    let member_manifest = realpath(&source_dir.join("Cargo.toml"));
    let packages = metadata.get("packages").and_then(Value::as_array)?;
    for package in packages {
        let manifest = package
            .get("manifest_path")
            .and_then(Value::as_str)
            .unwrap_or("");
        if realpath(Path::new(manifest)) != member_manifest {
            continue;
        }
        let bins = bin_targets(package);
        if bins.len() == 1 {
            return Some(bins[0].clone());
        }
        let name = package.get("name").cloned().unwrap_or_default();
        debug!("Package {name} does not have exactly one bin target: {bins:?}");
        return None;
    }
    None
}

fn bin_targets(package: &Value) -> Vec<String> {
    package
        .get("targets")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|t| {
            t.get("kind")
                .and_then(Value::as_array)
                .is_some_and(|k| k.iter().any(|k| k == "bin"))
        })
        .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_string))
        .collect()
}

/// `_warn_on_colliding_binaries`
fn warn_on_colliding_binaries(metadata: &Value) {
    // Insertion order, like the Python dict.
    let mut order: Vec<String> = Vec::new();
    let mut by_bin: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for package in metadata
        .get("packages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let name = package
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("None")
            .to_string();
        for bin in bin_targets(package) {
            if !by_bin.contains_key(&bin) {
                order.push(bin.clone());
            }
            by_bin.entry(bin).or_default().push(name.clone());
        }
    }
    for bin in order {
        let mut owners = by_bin[&bin].clone();
        if owners.len() > 1 {
            owners.sort();
            warn!(
                "Multiple workspace packages define a bin named '{bin}' ({}). They build to the same path in the shared target directory and overwrite each other; give each function a unique bin name to avoid relying on build ordering.",
                owners.join(", ")
            );
        }
    }
}

/// `RustCargoLambdaBuildAction` (`CargoLambdaBuild`)
pub struct RustCargoLambdaBuildAction {
    pub source_dir: PathBuf,
    pub mode: Option<String>,
    /// `unpatched_runtime` (in-process only; RPC callers never send it)
    pub runtime: Option<String>,
    pub architecture: String,
    pub handler: Option<String>,
    pub flags: Vec<String>,
    pub cargo: BinaryChecker,
    pub cargo_lambda: Arc<SubprocessCargoLambda>,
}

impl RustCargoLambdaBuildAction {
    /// `build_command` with `cargo` as the first element.
    pub fn build_command(&self, cargo: &Path) -> Vec<String> {
        let mut cmd = vec![cargo.display().to_string(), "lambda".into(), "build".into()];
        if self.mode.as_deref() != Some(build_mode::DEBUG) {
            cmd.push("--release".into());
        }
        let arm = self.architecture == Architecture::Arm64.as_str();
        let x86 = self.architecture == Architecture::X86_64.as_str();
        // provided.al2 only has GLIBC 2.26; `--arm64` would pick a newer one.
        if self.runtime.as_deref() == Some("provided.al2") {
            if arm {
                cmd.extend(["--target".into(), "aarch64-unknown-linux-gnu.2.26".into()]);
            }
            if x86 {
                cmd.extend(["--target".into(), "x86_64-unknown-linux-gnu.2.26".into()]);
            }
        } else if arm {
            cmd.push("--arm64".into());
        }
        if let Some(h) = self.handler.as_ref().filter(|h| !h.is_empty()) {
            cmd.extend(["--bin".into(), h.clone()]);
        }
        cmd.extend(self.flags.iter().cloned());
        cmd
    }
}

impl Action for RustCargoLambdaBuildAction {
    fn name(&self) -> &'static str {
        "CargoLambdaBuild"
    }
    fn purpose(&self) -> Purpose {
        Purpose::CompileSource
    }
    fn description(&self) -> &'static str {
        "Building the project using Cargo Lambda"
    }
    fn execute(&self) -> Result<(), ActionError> {
        let cargo = resolved_binary(&self.cargo)
            .ok_or_else(|| ActionError::Unknown("cargo binary was not resolved".into()))?;
        self.cargo_lambda
            .run(&self.build_command(&cargo), &self.source_dir)
            .map(|_| ())
    }
    fn describe(&self) -> String {
        format!("{:?}", &self.build_command(Path::new("cargo"))[1..])
    }
}

/// `RustCopyAndRenameAction` (`RustCopyAndRename`): `<target>/lambda/<bin>/bootstrap` ->
/// `<artifacts>/bootstrap`.
pub struct RustCopyAndRenameAction {
    pub source_dir: PathBuf,
    pub artifacts_dir: PathBuf,
    pub handler: Option<String>,
    pub cargo: BinaryChecker,
    pub cargo_lambda: Arc<SubprocessCargoLambda>,
}

impl RustCopyAndRenameAction {
    fn layout(&self) -> Option<WorkspaceLayout> {
        let cargo = resolved_binary(&self.cargo)?;
        Some(
            self.cargo_lambda
                .resolve_workspace_layout(&cargo, &self.source_dir),
        )
    }

    pub fn base_path(&self) -> PathBuf {
        match self
            .layout()
            .and_then(|l| l.target_directory)
            .filter(|t| !t.is_empty())
        {
            Some(t) => Path::new(&t).join("lambda"),
            None => self.source_dir.join("target").join("lambda"),
        }
    }

    /// `binary_path`. Its errors are not `ActionFailedError`s upstream: they surface as
    /// `WorkflowUnknownError`.
    pub fn binary_path(&self) -> Result<PathBuf, ActionError> {
        let base = self.base_path();
        let name = self
            .handler
            .clone()
            .filter(|h| !h.is_empty())
            .or_else(|| self.layout().and_then(|l| l.binary_name))
            .filter(|h| !h.is_empty());
        if let Some(name) = name {
            let p = base.join(name).join("bootstrap");
            debug!("copying function binary from {}", p.display());
            return Ok(p);
        }
        let output = listdir(&base).map_err(|e| ActionError::Unknown(py_os_error(&e, &base)))?;
        if output.len() == 1 {
            let p = base.join(&output[0]).join("bootstrap");
            debug!("copying function binary from {}", p.display());
            return Ok(p);
        }
        warn!(
            "unexpected list of binary directories: [{}]",
            output.join(", ")
        );
        Err(ActionError::Unknown(cargo_lambda_failed(
            "unable to find function binary, use the option `artifact_executable_name` to specify the name",
        )))
    }
}

/// `str(OSError)` for the common errnos: `[Errno 2] No such file or directory: '<path>'`.
fn py_os_error(e: &std::io::Error, path: &Path) -> String {
    let Some(code) = e.raw_os_error() else {
        return e.to_string();
    };
    let text = e.to_string();
    let msg = text
        .strip_suffix(&format!(" (os error {code})"))
        .unwrap_or(&text);
    format!(
        "[Errno {code}] {msg}: {}",
        crate::utils::py_str_repr(&path.display().to_string())
    )
}

impl Action for RustCopyAndRenameAction {
    fn name(&self) -> &'static str {
        "RustCopyAndRename"
    }
    fn purpose(&self) -> Purpose {
        Purpose::CopySource
    }
    fn description(&self) -> &'static str {
        "Copy Rust executable, renaming if needed"
    }
    fn execute(&self) -> Result<(), ActionError> {
        if !self.artifacts_dir.exists() {
            std::fs::create_dir_all(&self.artifacts_dir)?;
        }
        let from = self.binary_path()?;
        let to = self.artifacts_dir.join("bootstrap");
        debug!(
            "copying function binary from {} to {}",
            from.display(),
            to.display()
        );
        copy2(&from, &to).map_err(|e| ActionError::Unknown(py_os_error(&e, &from)))
    }
    fn describe(&self) -> String {
        format!(
            "{} -> {}",
            self.source_dir.display(),
            self.artifacts_dir.join("bootstrap").display()
        )
    }
}

/// `RustCargoLambdaWorkflow`
pub struct RustCargoLambdaWorkflow {
    params: BuildParams,
    actions: Vec<Box<dyn Action>>,
}

/// Upstream zips two resolvers (`cargo`, `cargo-lambda`) with the ONE default validator, so only
/// `cargo` is resolved by `sanitize`; neither resolver gets the executable search paths.
fn cargo_binary(params: &BuildParams) -> BinaryChecker {
    BinaryChecker {
        resolver: PathResolver {
            binary: "cargo".into(),
            runtime: params.runtime.clone(),
            additional_binaries: vec![],
            executable_search_paths: vec![],
        },
        validator: Box::new(RuntimeValidator {
            runtime: params.runtime.clone(),
            architecture: params.architecture.clone(),
        }),
    }
}

impl RustCargoLambdaWorkflow {
    pub fn new(params: BuildParams) -> Result<Self, LambdaBuilderError> {
        let handler = params
            .option("artifact_executable_name")
            .and_then(Value::as_str)
            .map(str::to_string);
        // shortcut: a non-list `cargo_lambda_flags` (a string would be spread into characters
        // upstream) is ignored; SAM CLI always sends a list.
        let flags = params
            .option("cargo_lambda_flags")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|v| {
                        v.as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| v.to_string())
                    })
                    .collect()
            })
            .unwrap_or_default();
        let cargo_lambda = Arc::new(SubprocessCargoLambda::default());
        let actions: Vec<Box<dyn Action>> = vec![
            Box::new(RustCargoLambdaBuildAction {
                source_dir: params.source_dir.clone(),
                mode: params.mode.clone(),
                runtime: params.unpatched_runtime.clone(),
                architecture: params.architecture.clone(),
                handler: handler.clone(),
                flags,
                cargo: cargo_binary(&params),
                cargo_lambda: cargo_lambda.clone(),
            }),
            Box::new(RustCopyAndRenameAction {
                source_dir: params.source_dir.clone(),
                artifacts_dir: params.artifacts_dir.clone(),
                handler,
                cargo: cargo_binary(&params),
                cargo_lambda,
            }),
        ];
        Ok(Self { params, actions })
    }

    pub fn boxed(params: BuildParams) -> Result<Box<dyn Workflow>, LambdaBuilderError> {
        Ok(Box::new(Self::new(params)?))
    }
}

impl Workflow for RustCargoLambdaWorkflow {
    fn info(&self) -> &WorkflowInfo {
        &INFO
    }
    fn params(&self) -> &BuildParams {
        &self.params
    }
    fn binaries(&self) -> Vec<BinaryChecker> {
        vec![cargo_binary(&self.params)]
    }
    fn actions(&self) -> &[Box<dyn Action>] {
        &self.actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn build_action(
        mode: Option<&str>,
        runtime: Option<&str>,
        arch: &str,
        handler: Option<&str>,
        flags: &[&str],
    ) -> RustCargoLambdaBuildAction {
        RustCargoLambdaBuildAction {
            source_dir: "/src".into(),
            mode: mode.map(str::to_string),
            runtime: runtime.map(str::to_string),
            architecture: arch.into(),
            handler: handler.map(str::to_string),
            flags: flags.iter().map(|s| s.to_string()).collect(),
            cargo: cargo_binary(&BuildParams::new("/s", "/a", "/t", "/s/Cargo.toml")),
            cargo_lambda: Arc::default(),
        }
    }

    /// Upstream `tests/unit/workflows/rust_cargo/test_actions.py` argv cases.
    #[test]
    fn build_command_matches_upstream() {
        let c = |a: RustCargoLambdaBuildAction| a.build_command(Path::new("path/to/cargo"));
        let base = ["path/to/cargo", "lambda", "build"];
        let v = |rest: &[&str]| -> Vec<String> {
            base.iter().chain(rest).map(|s| s.to_string()).collect()
        };
        assert_eq!(
            c(build_action(None, None, "x86_64", None, &[])),
            v(&["--release"])
        );
        assert_eq!(
            c(build_action(Some("debug"), None, "x86_64", None, &[])),
            v(&[])
        );
        assert_eq!(
            c(build_action(
                Some("debug"),
                None,
                "arm64",
                Some("foo"),
                &["--package", "foo"]
            )),
            v(&["--arm64", "--bin", "foo", "--package", "foo"])
        );
        assert_eq!(
            c(build_action(None, Some("provided.al2"), "arm64", None, &[])),
            v(&["--release", "--target", "aarch64-unknown-linux-gnu.2.26"])
        );
        assert_eq!(
            c(build_action(
                None,
                Some("provided.al2"),
                "x86_64",
                None,
                &[]
            )),
            v(&["--release", "--target", "x86_64-unknown-linux-gnu.2.26"])
        );
        assert_eq!(
            c(build_action(
                None,
                Some("provided.al2023"),
                "arm64",
                None,
                &[]
            )),
            v(&["--release", "--arm64"])
        );
    }

    #[test]
    fn binary_name_from_metadata() {
        let d = tempfile::tempdir().unwrap();
        let ws = realpath(d.path());
        std::fs::create_dir_all(ws.join("bar")).unwrap();
        let md = json!({
            "target_directory": ws.join("target"),
            "packages": [
                {"name": "foo", "manifest_path": ws.join("foo/Cargo.toml"),
                 "targets": [{"name": "foo", "kind": ["bin"]}, {"name": "bootstrap", "kind": ["bin"]}]},
                {"name": "bar", "manifest_path": ws.join("bar/Cargo.toml"),
                 "targets": [{"name": "bar", "kind": ["bin"]}, {"name": "barlib", "kind": ["lib"]}]},
            ]
        });
        assert_eq!(
            find_binary_name(&md, &ws.join("bar")).as_deref(),
            Some("bar")
        );
        assert_eq!(find_binary_name(&md, &ws.join("foo")), None);
        assert_eq!(find_binary_name(&md, &ws), None);
    }

    #[test]
    fn copy_falls_back_to_the_only_directory() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("src");
        let bin = src.join("target/lambda/only");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("bootstrap"), b"elf").unwrap();
        let mut p = BuildParams::new(&src, d.path().join("art"), "/t", src.join("Cargo.toml"));
        // A runtime no `cargo` resolves under keeps the metadata lookup out of the test.
        p.runtime = Some("provided".into());
        let action = RustCopyAndRenameAction {
            source_dir: src.clone(),
            artifacts_dir: d.path().join("art"),
            handler: None,
            cargo: BinaryChecker {
                resolver: PathResolver {
                    binary: "no-such-cargo-xyz".into(),
                    runtime: None,
                    additional_binaries: vec![],
                    executable_search_paths: vec![],
                },
                validator: Box::new(RuntimeValidator {
                    runtime: p.runtime.clone(),
                    architecture: "x86_64".into(),
                }),
            },
            cargo_lambda: Arc::default(),
        };
        action.execute().unwrap();
        assert_eq!(
            std::fs::read(d.path().join("art/bootstrap")).unwrap(),
            b"elf"
        );
        std::fs::create_dir_all(src.join("target/lambda/other")).unwrap();
        assert_eq!(
            action.binary_path().unwrap_err(),
            ActionError::Unknown("Cargo Lambda failed: unable to find function binary, use the option `artifact_executable_name` to specify the name".into())
        );
        let _ = std::fs::remove_dir_all(src.join("target"));
        assert_eq!(
            action.binary_path().unwrap_err(),
            ActionError::Unknown(format!(
                "[Errno 2] No such file or directory: '{}'",
                src.join("target/lambda").display()
            ))
        );
    }
}
