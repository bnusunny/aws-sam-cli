//! Actions a workflow runs in order. Upstream: `aws_lambda_builders/actions.py`.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use tracing::{debug, warn};

use crate::error::ActionError;
use crate::utils::{self, copy2, copytree, create_symlink_or_copy, is_symlink, listdir_os};

/// Upstream `Purpose`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    ResolveDependencies,
    CopySource,
    LinkSource,
    CopyDependencies,
    MoveDependencies,
    CompileSource,
    CleanUp,
}

impl Purpose {
    pub fn as_str(self) -> &'static str {
        match self {
            Purpose::ResolveDependencies => "RESOLVE_DEPENDENCIES",
            Purpose::CopySource => "COPY_SOURCE",
            Purpose::LinkSource => "LINK_SOURCE",
            Purpose::CopyDependencies => "COPY_DEPENDENCIES",
            Purpose::MoveDependencies => "MOVE_DEPENDENCIES",
            Purpose::CompileSource => "COMPILE_SOURCE",
            Purpose::CleanUp => "CLEAN_UP",
        }
    }
}

/// Upstream `BaseAction`. `name()` is the `NAME` shown in logs and error messages.
pub trait Action: Send + Sync {
    fn name(&self) -> &'static str;
    fn purpose(&self) -> Purpose;
    fn description(&self) -> &'static str {
        ""
    }
    fn execute(&self) -> Result<(), ActionError>;
    /// What the action operates on, for tests and `Debug` (upstream asserts on constructor args).
    fn describe(&self) -> String {
        String::new()
    }
}

impl fmt::Debug for dyn Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}({})", self.name(), self.describe())
    }
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

/// `CopySourceAction`
#[derive(Debug, Clone)]
pub struct CopySourceAction {
    pub source_dir: PathBuf,
    pub dest_dir: PathBuf,
    pub excludes: Vec<String>,
    pub maintain_symlinks: bool,
}

impl CopySourceAction {
    pub fn new(
        source_dir: impl Into<PathBuf>,
        dest_dir: impl Into<PathBuf>,
        excludes: &[&str],
    ) -> Self {
        Self {
            source_dir: source_dir.into(),
            dest_dir: dest_dir.into(),
            excludes: s(excludes),
            maintain_symlinks: false,
        }
    }

    pub fn maintain_symlinks(mut self, v: bool) -> Self {
        self.maintain_symlinks = v;
        self
    }
}

impl Action for CopySourceAction {
    fn name(&self) -> &'static str {
        "CopySource"
    }
    fn purpose(&self) -> Purpose {
        Purpose::CopySource
    }
    fn description(&self) -> &'static str {
        "Copying source code while skipping certain commonly excluded files"
    }
    fn execute(&self) -> Result<(), ActionError> {
        Ok(copytree(
            &self.source_dir,
            &self.dest_dir,
            &self.excludes,
            self.maintain_symlinks,
        )?)
    }
    fn describe(&self) -> String {
        format!(
            "{} -> {}",
            self.source_dir.display(),
            self.dest_dir.display()
        )
    }
}

/// `LinkSourceAction`: symlink every top-level entry of `source_dir` into `dest_dir`.
#[derive(Debug, Clone)]
pub struct LinkSourceAction {
    pub source_dir: PathBuf,
    pub dest_dir: PathBuf,
}

impl LinkSourceAction {
    fn points_into_source(&self, link_path: &Path) -> bool {
        let Ok(target) = fs::read_link(link_path) else {
            return false;
        };
        let target = if target.is_absolute() {
            target
        } else {
            link_path.parent().unwrap_or(Path::new("")).join(target)
        };
        let target_parent = utils::normpath(&target)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        if !target_parent.is_dir() {
            return false;
        }
        match (
            fs::canonicalize(&target_parent),
            fs::canonicalize(&self.source_dir),
        ) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
    }
}

impl Action for LinkSourceAction {
    fn name(&self) -> &'static str {
        "LinkSource"
    }
    fn purpose(&self) -> Purpose {
        Purpose::LinkSource
    }
    fn description(&self) -> &'static str {
        "Linking source code to the target folder"
    }
    fn execute(&self) -> Result<(), ActionError> {
        if !self.source_dir.is_dir() {
            warn!(
                "Skipping link operation since source {} does not exist",
                self.source_dir.display()
            );
            return Ok(());
        }
        let source_files: BTreeSet<OsString> = listdir_os(&self.source_dir)?.into_iter().collect();
        for name in &source_files {
            let source_path = self.source_dir.join(name);
            let destination_path = self.dest_dir.join(name);
            if is_symlink(&destination_path) || destination_path.is_file() {
                fs::remove_file(&destination_path)?;
            } else if destination_path.is_dir() {
                fs::remove_dir_all(&destination_path)?;
            } else if let Some(parent) = destination_path.parent() {
                fs::create_dir_all(parent)?;
            }
            create_symlink_or_copy(&source_path, &destination_path)?;
        }
        // Prune dangling links into the source whose target no longer exists.
        if self.dest_dir.is_dir() {
            for name in listdir_os(&self.dest_dir)? {
                if source_files.contains(&name) {
                    continue;
                }
                let stale = self.dest_dir.join(&name);
                if !is_symlink(&stale) || stale.exists() || !self.points_into_source(&stale) {
                    continue;
                }
                debug!(
                    "Removing {}: a link to a source that no longer exists",
                    stale.display()
                );
                fs::remove_file(&stale)?;
            }
        }
        Ok(())
    }
    fn describe(&self) -> String {
        format!(
            "{} -> {}",
            self.source_dir.display(),
            self.dest_dir.display()
        )
    }
}

/// `LinkSinglePathAction` (its upstream `NAME` is also `LinkSource`).
#[derive(Debug, Clone)]
pub struct LinkSinglePathAction {
    pub source: PathBuf,
    pub dest: PathBuf,
}

impl Action for LinkSinglePathAction {
    fn name(&self) -> &'static str {
        "LinkSource"
    }
    fn purpose(&self) -> Purpose {
        Purpose::LinkSource
    }
    fn description(&self) -> &'static str {
        "Creates symbolic link at destination, pointing to source"
    }
    fn execute(&self) -> Result<(), ActionError> {
        if !self.source.exists() {
            debug!(
                "Source path {} does not exist, skipping generating symlink",
                self.source.display()
            );
            return Ok(());
        }
        if !self.dest.exists() {
            if let Some(parent) = self.dest.parent() {
                fs::create_dir_all(parent)?;
            }
        }
        Ok(create_symlink_or_copy(&self.source, &self.dest)?)
    }
    fn describe(&self) -> String {
        format!("{} -> {}", self.source.display(), self.dest.display())
    }
}

/// `DependencyManager`: top-level entries of `artifact_dir` that are not source (or manifest-dir)
/// entries; `node_modules` is never counted as source.
#[derive(Debug, Clone)]
pub struct DependencyManager {
    pub source_dir: PathBuf,
    pub artifact_dir: PathBuf,
    pub dest_dir: PathBuf,
    pub manifest_dir: Option<PathBuf>,
}

impl DependencyManager {
    const IGNORE_LIST: &'static [&'static str] = &["node_modules"];

    fn source_files_exclude_deps(dir: &Path) -> std::io::Result<BTreeSet<OsString>> {
        let mut set: BTreeSet<OsString> = listdir_os(dir)?.into_iter().collect();
        for item in Self::IGNORE_LIST {
            set.remove(std::ffi::OsStr::new(item));
        }
        Ok(set)
    }

    pub fn dependencies(&self) -> std::io::Result<BTreeSet<OsString>> {
        let mut source = Self::source_files_exclude_deps(&self.source_dir)?;
        if let Some(m) = &self.manifest_dir {
            source.extend(Self::source_files_exclude_deps(m)?);
        }
        Ok(listdir_os(&self.artifact_dir)?
            .into_iter()
            .filter(|n| !source.contains(n))
            .collect())
    }

    pub fn source_dest(&self) -> std::io::Result<Vec<(PathBuf, PathBuf)>> {
        Ok(self
            .dependencies()?
            .into_iter()
            .map(|d| (self.artifact_dir.join(&d), self.dest_dir.join(&d)))
            .collect())
    }
}

/// `CopyDependenciesAction`
#[derive(Debug, Clone)]
pub struct CopyDependenciesAction {
    pub deps: DependencyManager,
    pub maintain_symlinks: bool,
}

impl Action for CopyDependenciesAction {
    fn name(&self) -> &'static str {
        "CopyDependencies"
    }
    fn purpose(&self) -> Purpose {
        Purpose::CopyDependencies
    }
    fn description(&self) -> &'static str {
        "Copying dependencies while skipping source file"
    }
    fn execute(&self) -> Result<(), ActionError> {
        for (src, dst) in self.deps.source_dest()? {
            if is_symlink(&src) && self.maintain_symlinks {
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                let linkto = fs::read_link(&src)?;
                create_symlink_or_copy(&linkto, &dst)?;
            } else if src.is_dir() {
                copytree(&src, &dst, &[], self.maintain_symlinks)?;
            } else {
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                copy2(&src, &dst)?;
            }
        }
        Ok(())
    }
    fn describe(&self) -> String {
        format!(
            "{} -> {}",
            self.deps.artifact_dir.display(),
            self.deps.dest_dir.display()
        )
    }
}

/// `MoveDependenciesAction`
#[derive(Debug, Clone)]
pub struct MoveDependenciesAction {
    pub deps: DependencyManager,
}

/// `shutil.move`: rename, or (when rename fails, e.g. across file systems or into a missing
/// parent) copy + delete. The copy keeps symlinks verbatim, like `copytree(symlinks=True)`.
pub fn move_path(src: &Path, dst: &Path) -> std::io::Result<()> {
    // `os.path.isdir` follows a symlinked destination, as upstream does.
    let real_dst = if dst.is_dir() {
        let real = dst.join(src.file_name().unwrap_or_default());
        if real.exists() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("Destination path '{}' already exists", real.display()),
            ));
        }
        real
    } else {
        dst.to_path_buf()
    };
    if fs::rename(src, &real_dst).is_ok() {
        return Ok(());
    }
    if is_symlink(src) {
        utils::symlink(&fs::read_link(src)?, &real_dst)?;
        fs::remove_file(src)
    } else if src.is_dir() {
        utils::copytree_keep_links(src, &real_dst)?;
        fs::remove_dir_all(src)
    } else {
        copy2(src, &real_dst)?;
        fs::remove_file(src)
    }
}

impl Action for MoveDependenciesAction {
    fn name(&self) -> &'static str {
        "MoveDependencies"
    }
    fn purpose(&self) -> Purpose {
        Purpose::MoveDependencies
    }
    fn description(&self) -> &'static str {
        "Moving dependencies while skipping source file"
    }
    fn execute(&self) -> Result<(), ActionError> {
        for (src, dst) in self.deps.source_dest()? {
            if src.is_file() {
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
            }
            move_path(&src, &dst)?;
        }
        Ok(())
    }
    fn describe(&self) -> String {
        format!(
            "{} -> {}",
            self.deps.artifact_dir.display(),
            self.deps.dest_dir.display()
        )
    }
}

/// `CleanUpAction`: empty a directory but keep it.
#[derive(Debug, Clone)]
pub struct CleanUpAction {
    pub target_dir: PathBuf,
}

impl Action for CleanUpAction {
    fn name(&self) -> &'static str {
        "CleanUp"
    }
    fn purpose(&self) -> Purpose {
        Purpose::CleanUp
    }
    fn description(&self) -> &'static str {
        "Cleaning up the target folder"
    }
    fn execute(&self) -> Result<(), ActionError> {
        if !self.target_dir.is_dir() {
            debug!(
                "Clean up action: {} does not exist and will be skipped.",
                self.target_dir.display()
            );
            return Ok(());
        }
        for name in listdir_os(&self.target_dir)? {
            let p = self.target_dir.join(name);
            if is_symlink(&p) || !p.is_dir() {
                fs::remove_file(&p)?;
            } else {
                fs::remove_dir_all(&p)?;
            }
        }
        Ok(())
    }
    fn describe(&self) -> String {
        self.target_dir.display().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dependency_manager_excludes_source_and_manifest_entries_but_not_node_modules() {
        let t = tempfile::tempdir().unwrap();
        let (src, man, art) = (t.path().join("s"), t.path().join("m"), t.path().join("a"));
        for d in [&src, &man, &art] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(src.join("app.js"), "").unwrap();
        fs::create_dir(src.join("node_modules")).unwrap();
        fs::write(man.join("package.json"), "").unwrap();
        for n in ["app.js", "package.json", "node_modules", "extra"] {
            fs::write(art.join(n), "").unwrap();
        }
        let dm = DependencyManager {
            source_dir: src,
            artifact_dir: art,
            dest_dir: t.path().join("d"),
            manifest_dir: Some(man),
        };
        let deps: Vec<OsString> = dm.dependencies().unwrap().into_iter().collect();
        assert_eq!(
            deps,
            vec![OsString::from("extra"), OsString::from("node_modules")]
        );
    }

    #[test]
    fn clean_up_empties_but_keeps_dir() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir_all(t.path().join("x/y")).unwrap();
        fs::write(t.path().join("x/f"), "").unwrap();
        CleanUpAction {
            target_dir: t.path().join("x"),
        }
        .execute()
        .unwrap();
        assert!(t.path().join("x").is_dir());
        assert!(listdir_os(&t.path().join("x")).unwrap().is_empty());
        // missing dir is a no-op
        CleanUpAction {
            target_dir: t.path().join("nope"),
        }
        .execute()
        .unwrap();
    }

    /// H1: `shutil.move` falls back to `copytree(symlinks=True)` when `rename` fails (here: the
    /// destination's parent does not exist yet), which keeps link text as written.
    #[cfg(unix)]
    #[test]
    fn move_dependencies_fallback_keeps_relative_symlinks() {
        let t = tempfile::tempdir().unwrap();
        let (src, art) = (t.path().join("s"), t.path().join("a"));
        fs::create_dir_all(&src).unwrap();
        let bin = art.join("node_modules/.bin");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(art.join("node_modules/semver/bin")).unwrap();
        fs::write(art.join("node_modules/semver/bin/semver.js"), "x").unwrap();
        std::os::unix::fs::symlink("../semver/bin/semver.js", bin.join("semver")).unwrap();
        std::os::unix::fs::symlink("nowhere", bin.join("dangling")).unwrap();
        let dest = t.path().join("deps/new");
        MoveDependenciesAction {
            deps: DependencyManager {
                source_dir: src,
                artifact_dir: art.clone(),
                dest_dir: dest.clone(),
                manifest_dir: None,
            },
        }
        .execute()
        .unwrap();
        let moved = dest.join("node_modules/.bin");
        assert_eq!(
            fs::read_link(moved.join("semver")).unwrap(),
            Path::new("../semver/bin/semver.js")
        );
        assert_eq!(
            fs::read_link(moved.join("dangling")).unwrap(),
            Path::new("nowhere")
        );
        assert!(moved.join("semver").is_file(), "link resolves");
        assert!(!art.join("node_modules").exists(), "source removed");
    }

    #[cfg(unix)]
    #[test]
    fn link_source_links_children_and_prunes_dangling_links_into_source() {
        let t = tempfile::tempdir().unwrap();
        let (src, dst) = (t.path().join("s"), t.path().join("d"));
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(src.join("a"), "").unwrap();
        std::os::unix::fs::symlink(src.join("gone"), dst.join("gone")).unwrap();
        fs::write(dst.join("a"), "old").unwrap();
        LinkSourceAction {
            source_dir: src.clone(),
            dest_dir: dst.clone(),
        }
        .execute()
        .unwrap();
        assert!(is_symlink(&dst.join("a")));
        assert!(!is_symlink(&dst.join("gone")) && !dst.join("gone").exists());
    }
}
