//! `nodejs_npm` workflow (`NodejsNpmBuilder`). Upstream: `workflows/nodejs_npm/{workflow,actions,utils}.py`.

pub mod lockfile_closure;
pub mod npm;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use regex::Regex;
use serde_json::Value;
use tracing::{debug, info, warn};

use crate::actions::{
    Action, CleanUpAction, CopyDependenciesAction, CopySourceAction, DependencyManager,
    LinkSinglePathAction, MoveDependenciesAction, Purpose,
};
use crate::error::{ActionError, LambdaBuilderError};
use crate::utils::{copy2, create_symlink_or_copy, extract_tarfile, listdir, normpath, realpath};
use crate::workflow::{
    BinaryChecker, BuildDirectory, BuildInSourceSupport, BuildParams, PathResolver,
    RuntimeValidator, Workflow, WorkflowInfo,
};

use lockfile_closure::{dev_packages, production_closure};
use npm::SubprocessNpm;

pub static INFO: WorkflowInfo = WorkflowInfo {
    name: "NodejsNpmBuilder",
    language: "nodejs",
    dependency_manager: Some("npm"),
    application_framework: None,
    build_in_source_support: BuildInSourceSupport::OptionallySupported,
    default_build_dir: BuildDirectory::Artifacts,
};

pub const EXCLUDED_FILES: &[&str] = &[".aws-sam", ".git"];
pub const EXPERIMENTAL_FLAG_NODEJS_MONOREPO: &str = "experimentalNodejsMonorepo";
/// npm>=8.8.0 supports --install-links
pub const MINIMUM_NPM_VERSION_INSTALL_LINKS: (u32, u32) = (8, 8);

pub fn is_nodejs_monorepo_support_enabled(flags: &[String]) -> bool {
    flags.iter().any(|f| f == EXPERIMENTAL_FLAG_NODEJS_MONOREPO)
}

fn npm_err(e: LambdaBuilderError) -> ActionError {
    ActionError::Failed(e.to_string())
}

/// `NodejsNpmPackAction` (`NpmPack`): `npm pack -q file:<manifest dir>` in scratch, extracted.
pub struct NpmPackAction {
    pub artifacts_dir: PathBuf,
    pub scratch_dir: PathBuf,
    pub manifest_path: PathBuf,
    pub npm: Arc<SubprocessNpm>,
}

impl Action for NpmPackAction {
    fn name(&self) -> &'static str {
        "NpmPack"
    }
    fn purpose(&self) -> Purpose {
        Purpose::CopySource
    }
    fn description(&self) -> &'static str {
        "Packaging source using NPM"
    }
    fn execute(&self) -> Result<(), ActionError> {
        let dir = crate::utils::abspath(self.manifest_path.parent().unwrap_or(Path::new("")));
        let package_path = format!("file:{}", dir.display());
        debug!(
            "NODEJS packaging {package_path} to {}",
            self.scratch_dir.display()
        );
        let out = self
            .npm
            .run(&["pack", "-q", &package_path], Some(&self.scratch_dir))
            .map_err(npm_err)?;
        let tarfile_name = out.lines().last().unwrap_or("").to_string();
        let tarfile = self.scratch_dir.join(&tarfile_name);
        debug!("NODEJS extracting to {}", self.artifacts_dir.display());
        extract_tarfile(&tarfile, &self.artifacts_dir)
            .map_err(|e| ActionError::Unknown(e.to_string()))
    }
}

/// Which npm install command (`NpmInstall` / `NpmUpdate` / `NpmCI`) with which flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallKind {
    Install { install_links: bool, omit_dev: bool },
    Update { omit_dev: bool },
    Ci { install_links: bool },
}

/// `NodejsNpmInstallAction` / `NodejsNpmUpdateAction` / `NodejsNpmCIAction`.
pub struct NpmInstallAction {
    pub install_dir: PathBuf,
    pub kind: InstallKind,
    pub npm: Arc<SubprocessNpm>,
}

impl NpmInstallAction {
    pub fn args(&self) -> Vec<&'static str> {
        match self.kind {
            InstallKind::Install {
                install_links,
                omit_dev,
            } => {
                let mut v = vec!["install", "-q", "--no-audit", "--no-save"];
                if omit_dev {
                    v.push("--omit=dev");
                }
                if install_links {
                    v.push("--install-links");
                }
                v
            }
            InstallKind::Update { omit_dev } => {
                let mut v = vec!["update", "--no-audit", "--no-save"];
                if omit_dev {
                    v.push("--omit=dev");
                }
                v.extend(["--no-package-lock", "--install-links"]);
                v
            }
            InstallKind::Ci { install_links } => {
                let mut v = vec!["ci"];
                if install_links {
                    v.push("--install-links");
                }
                v
            }
        }
    }
}

impl Action for NpmInstallAction {
    fn name(&self) -> &'static str {
        match self.kind {
            InstallKind::Install { .. } => "NpmInstall",
            InstallKind::Update { .. } => "NpmUpdate",
            InstallKind::Ci { .. } => "NpmCI",
        }
    }
    fn purpose(&self) -> Purpose {
        Purpose::ResolveDependencies
    }
    fn execute(&self) -> Result<(), ActionError> {
        debug!("NODEJS {} in: {}", self.name(), self.install_dir.display());
        self.npm
            .run(&self.args(), Some(&self.install_dir))
            .map(|_| ())
            .map_err(npm_err)
    }
    fn describe(&self) -> String {
        format!(
            "npm {} (cwd {})",
            self.args().join(" "),
            self.install_dir.display()
        )
    }
}

/// `NodejsNpmrcAndLockfileCopyAction` (`CopyNpmrcAndLockfile`).
pub struct NpmrcAndLockfileCopyAction {
    pub artifacts_dir: PathBuf,
    pub source_dir: PathBuf,
}

impl Action for NpmrcAndLockfileCopyAction {
    fn name(&self) -> &'static str {
        "CopyNpmrcAndLockfile"
    }
    fn purpose(&self) -> Purpose {
        Purpose::CopySource
    }
    fn execute(&self) -> Result<(), ActionError> {
        for f in [".npmrc", "package-lock.json", "npm-shrinkwrap.json"] {
            let p = self.source_dir.join(f);
            if p.is_file() {
                copy2(&p, &self.artifacts_dir).map_err(|e| ActionError::Failed(e.to_string()))?;
            }
        }
        Ok(())
    }
}

/// `NodejsNpmrcCleanUpAction` (`CleanUpNpmrc`) / `NodejsNpmLockFileCleanUpAction` (`LockfileCleanUp`).
pub struct RemoveFileAction {
    pub name: &'static str,
    pub path: PathBuf,
}

impl Action for RemoveFileAction {
    fn name(&self) -> &'static str {
        self.name
    }
    fn purpose(&self) -> Purpose {
        Purpose::CopySource
    }
    fn execute(&self) -> Result<(), ActionError> {
        if self.path.is_file() {
            fs::remove_file(&self.path).map_err(|e| ActionError::Failed(e.to_string()))?;
        }
        Ok(())
    }
    fn describe(&self) -> String {
        self.path.display().to_string()
    }
}

fn npmrc_cleanup(dir: &Path) -> Box<dyn Action> {
    Box::new(RemoveFileAction {
        name: "CleanUpNpmrc",
        path: dir.join(".npmrc"),
    })
}

fn lockfile_cleanup(dir: &Path) -> Box<dyn Action> {
    Box::new(RemoveFileAction {
        name: "LockfileCleanUp",
        path: dir.join("node_modules").join(".package-lock.json"),
    })
}

/// `NodejsNpmTestAction` (`NpmTest`): `npm test --if-present` when `SAM_NPM_RUN_TEST_WITH_BUILD=true`.
pub struct NpmTestAction {
    pub install_dir: PathBuf,
    pub npm: Arc<SubprocessNpm>,
}

impl Action for NpmTestAction {
    fn name(&self) -> &'static str {
        "NpmTest"
    }
    fn purpose(&self) -> Purpose {
        Purpose::ResolveDependencies
    }
    fn execute(&self) -> Result<(), ActionError> {
        if std::env::var("SAM_NPM_RUN_TEST_WITH_BUILD").as_deref() == Ok("true") {
            debug!("NODEJS running tests in: {}", self.install_dir.display());
            self.npm
                .run(&["test", "--if-present"], Some(&self.install_dir))
                .map_err(npm_err)?;
        } else {
            debug!("NODEJS skipping tests");
        }
        Ok(())
    }
}

/// `NodejsNpmLinkDependencyClosureAction` (`NpmLinkDependencyClosure`): link only this function's
/// own production closure out of a hoisted workspace `node_modules`.
pub struct NpmLinkDependencyClosureAction {
    pub install_dir: PathBuf,
    pub project_root: PathBuf,
    pub artifacts_dir: PathBuf,
    pub npm: Arc<SubprocessNpm>,
}

fn node_modules_package_name() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^(?:@[^/\\:]+/)?[^.@/\\:][^/\\:]*$").expect("regex"))
}

impl NpmLinkDependencyClosureAction {
    fn is_inside(path: &Path, dir: &Path) -> bool {
        let parent = realpath(dir);
        let p = realpath(path);
        p != parent && p.starts_with(&parent)
    }

    fn validated_name(name: &str, package_dir: &Path) -> Result<String, ActionError> {
        if node_modules_package_name().is_match(name) {
            Ok(name.to_string())
        } else {
            Err(ActionError::Failed(format!(
                "{} claims the unusable package name {}",
                package_dir.display(),
                crate::utils::py_str_repr(name)
            )))
        }
    }

    fn link_name(package_dir: &Path) -> Result<String, ActionError> {
        let norm = normpath(package_dir);
        let segments: Vec<String> = norm
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        if let Some(i) = segments.iter().rposition(|s| s == "node_modules") {
            return Self::validated_name(&segments[i + 1..].join("/"), package_dir);
        }
        let manifest = package_dir.join("package.json");
        let name = fs::read_to_string(&manifest)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v.get("name").and_then(Value::as_str).map(str::to_string))
            .ok_or_else(|| {
                ActionError::Failed(format!(
                    "Cannot read the package name of {}",
                    package_dir.display()
                ))
            })?;
        Self::validated_name(&name, package_dir)
    }

    fn link(&self, package_dir: &Path, destination: &Path, name: &str) -> Result<(), ActionError> {
        let link_path = name
            .split('/')
            .fold(destination.to_path_buf(), |p, s| p.join(s));
        let real_destination = realpath(destination);
        let landing = normpath(
            &realpath(link_path.parent().unwrap_or(destination))
                .join(link_path.file_name().unwrap_or_default()),
        );
        if !landing.starts_with(&real_destination) {
            return Err(ActionError::Failed(format!(
                "{} would be linked outside the artifacts as {}",
                package_dir.display(),
                crate::utils::py_str_repr(name)
            )));
        }
        if let Some(p) = link_path.parent() {
            fs::create_dir_all(p)?;
        }
        Ok(create_symlink_or_copy(package_dir, &link_path)?)
    }

    fn outermost_packages(&self, closure: &[PathBuf]) -> Vec<PathBuf> {
        let excluded = [realpath(&self.project_root), realpath(&self.install_dir)];
        let candidates: Vec<PathBuf> = closure
            .iter()
            .map(|p| realpath(p))
            .filter(|p| !excluded.contains(p))
            .collect();
        candidates
            .iter()
            .filter(|p| !candidates.iter().any(|o| o != *p && p.starts_with(o)))
            .cloned()
            .collect()
    }

    fn packages_by_name(
        &self,
        dirs: Vec<PathBuf>,
    ) -> Result<BTreeMap<String, PathBuf>, ActionError> {
        let mut chosen: BTreeMap<String, PathBuf> = BTreeMap::new();
        for d in dirs {
            let name = Self::link_name(&d)?;
            if let Some(existing) = chosen.get(&name) {
                if Self::is_inside(&d, &self.install_dir) {
                    chosen.insert(name, d);
                } else {
                    warn!("Two installed copies of {name} claim the same name; keeping {} and ignoring {}", existing.display(), d.display());
                }
                continue;
            }
            chosen.insert(name, d);
        }
        Ok(chosen)
    }

    fn installed_packages(tree: &Path) -> std::io::Result<Vec<(String, PathBuf)>> {
        let mut out = Vec::new();
        let mut entries = listdir(tree)?;
        entries.sort();
        for e in entries {
            if e.starts_with('.') {
                continue;
            }
            let path = tree.join(&e);
            if e.starts_with('@') {
                if path.is_dir() {
                    let mut scoped = listdir(&path)?;
                    scoped.sort();
                    for s in scoped.into_iter().filter(|s| !s.starts_with('.')) {
                        out.push((format!("{e}/{s}"), path.join(&s)));
                    }
                }
                continue;
            }
            out.push((e, path));
        }
        Ok(out)
    }

    fn link_every_installed_package(&self, destination: &Path) -> Result<(), ActionError> {
        let (dev_dirs, dev_names) = dev_packages(&self.project_root, &self.install_dir);
        let mut chosen: BTreeMap<String, PathBuf> = BTreeMap::new();
        for dir in [&self.project_root, &self.install_dir] {
            let tree = dir.join("node_modules");
            if !tree.is_dir() {
                continue;
            }
            for (name, p) in Self::installed_packages(&tree)? {
                if dev_names.contains(&name) || dev_dirs.contains(&realpath(&p)) {
                    continue;
                }
                chosen.insert(name, p);
            }
        }
        if chosen.is_empty() {
            warn!("No installed dependencies were found for {}; the artifacts will have no node_modules", self.install_dir.display());
        }
        for (name, p) in chosen {
            self.link(&p, destination, &name)?;
        }
        Ok(())
    }
}

impl Action for NpmLinkDependencyClosureAction {
    fn name(&self) -> &'static str {
        "NpmLinkDependencyClosure"
    }
    fn purpose(&self) -> Purpose {
        Purpose::LinkSource
    }
    fn execute(&self) -> Result<(), ActionError> {
        let closure = production_closure(&self.project_root, &self.install_dir)
            .or_else(|| self.npm.resolve_dependency_closure(&self.install_dir));
        let destination = self.artifacts_dir.join("node_modules");
        let Some(closure) = closure else {
            return self.link_every_installed_package(&destination);
        };
        for (name, dir) in self.packages_by_name(self.outermost_packages(&closure))? {
            self.link(&dir, &destination, &name)?;
        }
        Ok(())
    }
}

/// `NodejsNpmWorkflow.can_use_install_links`: npm >= 8.8.
pub fn can_use_install_links(npm: &SubprocessNpm) -> Result<bool, LambdaBuilderError> {
    let v = npm.run(&["--version"], None)?;
    debug!("Currently installed version of npm is: {v}");
    let mut parts = v.split('.');
    let (Some(Ok(major)), Some(Ok(minor))) = (
        parts.next().map(str::parse::<u32>),
        parts.next().map(str::parse::<u32>),
    ) else {
        debug!("Failed to parse {v} output from npm for --install-links validation");
        return Ok(false);
    };
    Ok((major, minor) >= MINIMUM_NPM_VERSION_INSTALL_LINKS)
}

/// `NodejsNpmWorkflow.get_lockfile_path`: the lockfile npm will read from `install_dir`.
pub fn get_lockfile_path(install_dir: &Path, npm: &SubprocessNpm) -> Option<PathBuf> {
    let root = npm.resolve_project_root(install_dir)?;
    ["npm-shrinkwrap.json", "package-lock.json"]
        .iter()
        .map(|n| root.join(n))
        .find(|p| p.is_file())
}

/// `NodejsNpmWorkflow.get_install_action`
pub fn get_install_action(
    source_dir: &Path,
    install_dir: &Path,
    npm: &Arc<SubprocessNpm>,
    options: Option<&serde_json::Map<String, Value>>,
    is_building_in_source: bool,
    experimental_flags: &[String],
    omit_dev: bool,
) -> NpmInstallAction {
    let has_lock = source_dir.join("package-lock.json").is_file()
        || source_dir.join("npm-shrinkwrap.json").is_file();
    // Python truthiness of `build_options.get("use_npm_ci", False)`.
    let use_ci = options
        .and_then(|o| o.get("use_npm_ci"))
        .is_some_and(|v| match v {
            Value::Bool(b) => *b,
            Value::Null => false,
            Value::String(s) => !s.is_empty(),
            Value::Number(n) => n.as_f64() != Some(0.0),
            Value::Array(a) => !a.is_empty(),
            Value::Object(o) => !o.is_empty(),
        });
    let kind = if has_lock && use_ci {
        InstallKind::Ci {
            install_links: is_building_in_source,
        }
    } else if is_building_in_source {
        if is_nodejs_monorepo_support_enabled(experimental_flags)
            && get_lockfile_path(install_dir, npm).is_some()
        {
            InstallKind::Install {
                install_links: true,
                omit_dev,
            }
        } else {
            InstallKind::Update { omit_dev }
        }
    } else {
        InstallKind::Install {
            install_links: false,
            omit_dev,
        }
    };
    NpmInstallAction {
        install_dir: install_dir.to_path_buf(),
        kind,
        npm: npm.clone(),
    }
}

pub const UNSUPPORTED_NPM_VERSION_MESSAGE: &str = "Building in source was enabled, however the currently installed npm version does not support \
     --install-links. Please ensure that the npm version is at least 8.8.0. Switching to build in outside of the source directory.\n\
     https://docs.npmjs.com/cli/v8/using-npm/changelog#v880-2022-04-27";

/// `NodejsNpmWorkflow`
pub struct NodejsNpmWorkflow {
    params: BuildParams,
    pub build_dir: PathBuf,
    actions: Vec<Box<dyn Action>>,
}

impl NodejsNpmWorkflow {
    pub fn new(params: BuildParams) -> Result<Self, LambdaBuilderError> {
        Self::with_npm(params, Arc::new(SubprocessNpm::new()))
    }

    pub fn boxed(params: BuildParams) -> Result<Box<dyn Workflow>, LambdaBuilderError> {
        Ok(Box::new(Self::new(params)?))
    }

    pub fn with_npm(
        params: BuildParams,
        npm: Arc<SubprocessNpm>,
    ) -> Result<Self, LambdaBuilderError> {
        let mut build_dir = INFO.select_build_dir(&params, params.build_in_source);
        let p = &params;
        let mut actions: Vec<Box<dyn Action>> = Vec::new();
        if !p.manifest_path.is_file() {
            warn!("package.json file not found. Continuing the build without dependencies.");
            actions.push(Box::new(CopySourceAction::new(
                &p.source_dir,
                &p.artifacts_dir,
                EXCLUDED_FILES,
            )));
            return Ok(Self {
                params,
                build_dir,
                actions,
            });
        }
        let tar_dest_dir = p.scratch_dir.join("unpacked");
        let tar_package_dir = tar_dest_dir.join("package");
        let manifest_dir = p
            .manifest_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let mut in_source = build_dir == p.source_dir;
        let external_manifest = manifest_dir != p.source_dir;
        actions.push(Box::new(NpmPackAction {
            artifacts_dir: tar_dest_dir,
            scratch_dir: p.scratch_dir.clone(),
            manifest_path: p.manifest_path.clone(),
            npm: npm.clone(),
        }));
        actions.push(Box::new(NpmrcAndLockfileCopyAction {
            artifacts_dir: tar_package_dir.clone(),
            source_dir: p.source_dir.clone(),
        }));
        actions.push(Box::new(CopySourceAction::new(
            &tar_package_dir,
            &p.artifacts_dir,
            EXCLUDED_FILES,
        )));
        if external_manifest {
            actions.push(Box::new(CopySourceAction::new(
                &p.source_dir,
                &p.artifacts_dir,
                EXCLUDED_FILES,
            )));
        }
        if p.download_dependencies && in_source && !can_use_install_links(&npm)? {
            warn!("{UNSUPPORTED_NPM_VERSION_MESSAGE}");
            in_source = false;
            build_dir = INFO.select_build_dir(p, Some(false));
        }
        let install_dir = if in_source && external_manifest {
            manifest_dir.clone()
        } else {
            build_dir.clone()
        };
        if p.download_dependencies {
            actions.push(Box::new(get_install_action(
                &p.source_dir,
                &install_dir,
                &npm,
                p.options.as_ref(),
                in_source,
                &p.experimental_flags,
                true,
            )));
            actions.push(Box::new(NpmTestAction {
                install_dir: install_dir.clone(),
                npm: npm.clone(),
            }));
            if in_source && external_manifest {
                actions.push(Box::new(LinkSinglePathAction {
                    source: manifest_dir.join("node_modules"),
                    dest: p.source_dir.join("node_modules"),
                }));
            }
        } else if std::env::var("SAM_NPM_RUN_TEST_WITH_BUILD")
            .map(|v| v.to_lowercase())
            .as_deref()
            == Ok("true")
        {
            info!(
                "SAM_NPM_RUN_TEST_WITH_BUILD is set, but this build installs no dependencies of its own, so 'npm test' is not run for {}",
                install_dir.display()
            );
        }
        if in_source && (p.download_dependencies || p.dependencies_dir.is_none()) {
            let project_root = if is_nodejs_monorepo_support_enabled(&p.experimental_flags) {
                npm.resolve_project_root(&install_dir)
            } else {
                None
            };
            match project_root {
                Some(root) if realpath(&root) != realpath(&install_dir) => {
                    debug!(
                        "NODEJS npm installs into {} rather than {}; linking this function's own dependencies",
                        root.display(),
                        install_dir.display()
                    );
                    actions.push(Box::new(NpmLinkDependencyClosureAction {
                        install_dir: install_dir.clone(),
                        project_root: root,
                        artifacts_dir: p.artifacts_dir.clone(),
                        npm: npm.clone(),
                    }));
                }
                _ => actions.push(Box::new(LinkSinglePathAction {
                    source: p.source_dir.join("node_modules"),
                    dest: p.artifacts_dir.join("node_modules"),
                })),
            }
        }
        let cleanup = |build_dir: &Path| {
            let mut v = vec![npmrc_cleanup(&p.artifacts_dir)];
            if build_dir != p.source_dir {
                v.push(lockfile_cleanup(&p.artifacts_dir));
                if let Some(d) = &p.dependencies_dir {
                    v.push(lockfile_cleanup(d));
                }
            }
            v
        };
        let Some(deps_dir) = &p.dependencies_dir else {
            actions.extend(cleanup(&build_dir));
            return Ok(Self {
                params: params.clone(),
                build_dir,
                actions,
            });
        };
        if p.download_dependencies {
            actions.push(Box::new(CleanUpAction {
                target_dir: deps_dir.clone(),
            }));
            let deps = DependencyManager {
                source_dir: p.source_dir.clone(),
                artifact_dir: p.artifacts_dir.clone(),
                dest_dir: deps_dir.clone(),
                manifest_dir: Some(manifest_dir.clone()),
            };
            if p.combine_dependencies {
                actions.push(Box::new(CopyDependenciesAction {
                    deps,
                    maintain_symlinks: build_dir == p.source_dir,
                }));
            } else {
                actions.push(Box::new(MoveDependenciesAction { deps }));
            }
        } else if p.combine_dependencies {
            actions.push(Box::new(
                CopySourceAction::new(deps_dir, &p.artifacts_dir, &[]).maintain_symlinks(in_source),
            ));
        }
        actions.extend(cleanup(&build_dir));
        Ok(Self {
            params: params.clone(),
            build_dir,
            actions,
        })
    }
}

impl Workflow for NodejsNpmWorkflow {
    fn info(&self) -> &WorkflowInfo {
        &INFO
    }
    fn params(&self) -> &BuildParams {
        &self.params
    }
    /// Upstream overrides only the resolver (`npm`, without the search paths), keeping the no-op validator.
    fn binaries(&self) -> Vec<BinaryChecker> {
        vec![BinaryChecker {
            resolver: PathResolver {
                binary: "npm".into(),
                runtime: self.params.runtime.clone(),
                additional_binaries: vec![],
                executable_search_paths: vec![],
            },
            validator: Box::new(RuntimeValidator {
                runtime: self.params.runtime.clone(),
                architecture: self.params.architecture.clone(),
            }),
        }]
    }
    fn actions(&self) -> &[Box<dyn Action>] {
        &self.actions
    }
}

/// `NodejsNpmWorkflow.prepare_shared_project`: one install (dev deps kept) at a workspace root.
pub fn prepare_shared_project(
    project_root: &Path,
    experimental_flags: &[String],
) -> Result<(), LambdaBuilderError> {
    let fail = |reason: String| LambdaBuilderError::SharedProjectPreparation {
        project_root: project_root.display().to_string(),
        reason,
    };
    if !is_nodejs_monorepo_support_enabled(experimental_flags) {
        return Err(fail(format!(
            "the {EXPERIMENTAL_FLAG_NODEJS_MONOREPO} experimental flag is not enabled"
        )));
    }
    let npm = Arc::new(SubprocessNpm::new());
    if !can_use_install_links(&npm).map_err(|e| fail(e.to_string()))? {
        return Err(fail(
            "npm does not support --install-links (requires npm >= 8.8.0)".into(),
        ));
    }
    let action = get_install_action(
        project_root,
        project_root,
        &npm,
        None,
        true,
        experimental_flags,
        false,
    );
    debug!(
        "NODEJS installing shared dependencies for project root: {}",
        project_root.display()
    );
    action.execute().map_err(|e| fail(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_npm() -> bool {
        let found = !crate::utils::which("npm", &[]).is_empty();
        if !found {
            crate::skip("npm not on PATH");
        }
        found
    }

    fn names(wf: &NodejsNpmWorkflow) -> Vec<&'static str> {
        wf.actions().iter().map(|a| a.name()).collect()
    }

    fn setup() -> (tempfile::TempDir, BuildParams) {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("package.json"),
            r#"{"name":"x","version":"1.0.0"}"#,
        )
        .unwrap();
        let mut p = BuildParams::new(
            &src,
            t.path().join("a"),
            t.path().join("s"),
            src.join("package.json"),
        );
        p.runtime = Some("nodejs20.x".into());
        (t, p)
    }

    // Action lists from upstream tests/unit/workflows/nodejs_npm/test_workflow.py.

    #[test]
    fn no_manifest_copies_only() {
        let (_t, mut p) = setup();
        p.manifest_path = p.source_dir.join("nope.json");
        assert_eq!(
            names(&NodejsNpmWorkflow::new(p).unwrap()),
            vec!["CopySource"]
        );
    }

    #[test]
    fn out_of_source_actions() {
        let (_t, p) = setup();
        let wf = NodejsNpmWorkflow::new(p.clone()).unwrap();
        assert_eq!(
            names(&wf),
            vec![
                "NpmPack",
                "CopyNpmrcAndLockfile",
                "CopySource",
                "NpmInstall",
                "NpmTest",
                "CleanUpNpmrc",
                "LockfileCleanUp"
            ]
        );
        assert_eq!(wf.build_dir, p.artifacts_dir);
        let mut nodl = p.clone();
        nodl.download_dependencies = false;
        assert_eq!(
            names(&NodejsNpmWorkflow::new(nodl).unwrap()),
            vec![
                "NpmPack",
                "CopyNpmrcAndLockfile",
                "CopySource",
                "CleanUpNpmrc",
                "LockfileCleanUp"
            ]
        );
    }

    #[test]
    fn dependencies_dir_actions() {
        let (_t, mut p) = setup();
        p.dependencies_dir = Some(p.source_dir.parent().unwrap().join("deps"));
        assert_eq!(
            names(&NodejsNpmWorkflow::new(p.clone()).unwrap()),
            vec![
                "NpmPack",
                "CopyNpmrcAndLockfile",
                "CopySource",
                "NpmInstall",
                "NpmTest",
                "CleanUp",
                "CopyDependencies",
                "CleanUpNpmrc",
                "LockfileCleanUp",
                "LockfileCleanUp"
            ]
        );
        p.combine_dependencies = false;
        assert!(names(&NodejsNpmWorkflow::new(p.clone()).unwrap()).contains(&"MoveDependencies"));
        p.download_dependencies = false;
        p.combine_dependencies = true;
        assert_eq!(
            names(&NodejsNpmWorkflow::new(p).unwrap()),
            vec![
                "NpmPack",
                "CopyNpmrcAndLockfile",
                "CopySource",
                "CopySource",
                "CleanUpNpmrc",
                "LockfileCleanUp",
                "LockfileCleanUp"
            ]
        );
    }

    #[test]
    fn install_action_selection() {
        let (_t, p) = setup();
        let npm = Arc::new(SubprocessNpm::new());
        let opts: serde_json::Map<String, Value> =
            serde_json::from_str(r#"{"use_npm_ci": true}"#).unwrap();
        let a = get_install_action(
            &p.source_dir,
            &p.source_dir,
            &npm,
            Some(&opts),
            false,
            &[],
            true,
        );
        assert_eq!(
            a.kind,
            InstallKind::Install {
                install_links: false,
                omit_dev: true
            },
            "no lockfile -> no ci"
        );
        fs::write(p.source_dir.join("package-lock.json"), "{}").unwrap();
        let a = get_install_action(
            &p.source_dir,
            &p.source_dir,
            &npm,
            Some(&opts),
            true,
            &[],
            true,
        );
        assert_eq!(a.args(), vec!["ci", "--install-links"]);
        let a = get_install_action(&p.source_dir, &p.source_dir, &npm, None, true, &[], true);
        assert_eq!(
            a.args(),
            vec![
                "update",
                "--no-audit",
                "--no-save",
                "--omit=dev",
                "--no-package-lock",
                "--install-links"
            ]
        );
        if has_npm() {
            let flags = vec![EXPERIMENTAL_FLAG_NODEJS_MONOREPO.to_string()];
            let a =
                get_install_action(&p.source_dir, &p.source_dir, &npm, None, true, &flags, true);
            assert_eq!(
                a.args(),
                vec![
                    "install",
                    "-q",
                    "--no-audit",
                    "--no-save",
                    "--omit=dev",
                    "--install-links"
                ]
            );
        }
    }

    #[test]
    fn in_source_links_node_modules() {
        if !has_npm() {
            return;
        }
        let (_t, mut p) = setup();
        p.build_in_source = Some(true);
        let wf = NodejsNpmWorkflow::new(p.clone()).unwrap();
        assert_eq!(wf.build_dir, p.source_dir);
        assert_eq!(
            names(&wf),
            vec![
                "NpmPack",
                "CopyNpmrcAndLockfile",
                "CopySource",
                "NpmUpdate",
                "NpmTest",
                "LinkSource",
                "CleanUpNpmrc"
            ]
        );
    }

    #[test]
    fn link_names_come_from_the_path_and_are_validated() {
        assert_eq!(
            NpmLinkDependencyClosureAction::link_name(Path::new("/r/node_modules/@s/p")).unwrap(),
            "@s/p"
        );
        assert_eq!(
            NpmLinkDependencyClosureAction::link_name(Path::new(
                "/r/node_modules/a/node_modules/b"
            ))
            .unwrap(),
            "b"
        );
        assert!(
            NpmLinkDependencyClosureAction::validated_name("../evil", Path::new("/x")).is_err()
        );
        assert!(
            NpmLinkDependencyClosureAction::validated_name(".hidden", Path::new("/x")).is_err()
        );
    }

    #[test]
    fn shared_project_needs_the_flag() {
        let err = prepare_shared_project(Path::new("/x"), &[]).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Preparing the shared project root /x failed: the experimentalNodejsMonorepo experimental flag is not enabled"
        );
    }
}
