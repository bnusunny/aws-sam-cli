//! Shared by the Java workflows. Upstream: `workflows/java/{actions,utils}.py`, plus the JVM-version
//! check that `java_gradle/gradle_validator.py` and `java_maven/maven_validator.py` both carry.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use regex::Regex;
use tracing::{debug, warn};

use crate::actions::{move_path, Action, Purpose};
use crate::error::ActionError;
use crate::utils::{self, copy2, copystat, fnmatch, is_symlink, listdir_os};
use crate::workflow::{RuntimeValidator, ValidationError, Validator};

/// `java.utils.jar_file_filter`
pub fn jar_file_filter(name: &str) -> bool {
    name.ends_with(".jar")
}

/// `utils.copytree(source, destination, ignore=shutil.ignore_patterns(*excludes), include=include)`.
///
/// Same as [`utils::copytree`] (no `maintain_symlinks`), plus upstream's `include` rule: a file
/// (not a directory) whose name `include` rejects is skipped.
pub fn copytree_include(
    source: &Path,
    destination: &Path,
    excludes: &[String],
    include: Option<fn(&str) -> bool>,
) -> std::io::Result<()> {
    if include.is_none() {
        return utils::copytree(source, destination, excludes, false);
    }
    if !source.exists() {
        warn!(
            "Skipping copy operation since source {} does not exist",
            source.display()
        );
        return Ok(());
    }
    // A reused artifacts dir may hold `lib -> <shared>`: copy into a real dir, never through it.
    utils::materialize_symlinked_destination(destination)?;
    if !destination.exists() {
        fs::create_dir_all(destination)?;
        copystat(source, destination);
    }
    for name in listdir_os(source)? {
        let lossy = name.to_string_lossy();
        if excludes.iter().any(|p| fnmatch(&lossy, p)) {
            continue;
        }
        let new_source = source.join(&name);
        let new_destination = destination.join(&name);
        if let Some(inc) = include {
            if !new_source.is_dir() && !inc(&lossy) {
                debug!("File ({lossy}) doesn't satisfy the include rule, skipping it");
                continue;
            }
        }
        if new_source.is_dir() {
            copytree_include(&new_source, &new_destination, excludes, include)?;
        } else {
            if is_symlink(&new_destination) {
                fs::remove_file(&new_destination)?;
            }
            copy2(&new_source, &new_destination)?;
        }
    }
    Ok(())
}

/// `JavaCopyDependenciesAction`: copy `<artifacts>/lib` to `<dependencies>/lib`.
#[derive(Debug, Clone)]
pub struct JavaCopyDependenciesAction {
    pub artifacts_dir: PathBuf,
    pub dependencies_dir: PathBuf,
}

impl Action for JavaCopyDependenciesAction {
    fn name(&self) -> &'static str {
        "JavaCopyDependencies"
    }
    fn purpose(&self) -> Purpose {
        Purpose::CopySource
    }
    fn description(&self) -> &'static str {
        "Copying dependencies"
    }
    fn execute(&self) -> Result<(), ActionError> {
        let lib = self.dependencies_dir.join("lib");
        let run = || -> std::io::Result<()> {
            if !lib.exists() {
                fs::create_dir_all(&lib)?;
            }
            utils::copytree(&self.artifacts_dir.join("lib"), &lib, &[], false)
        };
        run().map_err(|e| ActionError::Failed(e.to_string()))
    }
    fn describe(&self) -> String {
        format!(
            "{} -> {}",
            self.artifacts_dir.display(),
            self.dependencies_dir.display()
        )
    }
}

/// `JavaMoveDependenciesAction`: `shutil.move(<artifacts>/lib, <dependencies>/lib)`.
#[derive(Debug, Clone)]
pub struct JavaMoveDependenciesAction {
    pub artifacts_dir: PathBuf,
    pub dependencies_dir: PathBuf,
}

impl Action for JavaMoveDependenciesAction {
    fn name(&self) -> &'static str {
        "JavaMoveDependencies"
    }
    fn purpose(&self) -> Purpose {
        Purpose::MoveDependencies
    }
    fn description(&self) -> &'static str {
        "Move dependencies"
    }
    fn execute(&self) -> Result<(), ActionError> {
        let lib = self.artifacts_dir.join("lib");
        if fs::symlink_metadata(&lib).is_err() {
            // The `FileNotFoundError` `shutil.move` ends in, as upstream reports it.
            return Err(ActionError::Failed(format!(
                "[Errno 2] No such file or directory: {}",
                utils::py_str_repr(&lib.display().to_string())
            )));
        }
        move_path(&lib, &self.dependencies_dir.join("lib"))
            .map_err(|e| ActionError::Failed(e.to_string()))
    }
    fn describe(&self) -> String {
        format!(
            "{} -> {}",
            self.artifacts_dir.display(),
            self.dependencies_dir.display()
        )
    }
}

/// The candidates of a Java build tool, or upstream's `ValueError` text.
pub fn tool_exec_paths(
    names: &[&str],
    search_paths: &[PathBuf],
    not_found: &str,
) -> Result<Vec<PathBuf>, String> {
    for n in names {
        let paths = utils::which(n, search_paths);
        if !paths.is_empty() {
            return Ok(paths);
        }
    }
    Err(not_found.to_string())
}

/// `GradleValidator` / `MavenValidator`: the runtime check, then a warning (never a failure)
/// when the tool's JVM is newer than the runtime's Java version.
pub struct JvmValidator {
    pub base: RuntimeValidator,
    /// Line prefixes of the `-version` output that carry the JVM version.
    pub line_prefixes: &'static [&'static str],
    /// Regex whose group 1 is the version.
    pub pattern: &'static str,
    /// The build-tool setting named in the warning.
    pub setting: &'static str,
}

impl JvmValidator {
    /// `_get_major_version`
    pub fn major_version(&self, tool: &Path) -> Option<String> {
        let out = Command::new(tool).arg("-version").output().ok()?;
        if !out.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let line = stdout
            .lines()
            .map(str::trim)
            .find(|l| self.line_prefixes.iter().any(|p| l.starts_with(p)))?;
        // shortcut: upstream crashes (AttributeError) when the line does not match; this treats
        // it as "no version" and only warns.
        let version = Regex::new(self.pattern)
            .ok()?
            .captures(line)?
            .get(1)?
            .as_str();
        let parts: Vec<&str> = version.split('.').collect();
        // Java 8 and earlier report `1.<major>`.
        if parts[0] == "1" {
            parts.get(1).map(|s| s.to_string())
        } else {
            Some(parts[0].to_string())
        }
    }
}

impl Validator for JvmValidator {
    fn validate(&self, runtime_path: &Path) -> Result<PathBuf, ValidationError> {
        self.base.check()?;
        let language_version = self
            .base
            .runtime
            .as_deref()
            .unwrap_or_default()
            .replace("java", "");
        match self.major_version(runtime_path) {
            Some(jvm) => {
                if let (Ok(j), Ok(l)) = (jvm.parse::<u32>(), language_version.parse::<u32>()) {
                    if j > l {
                        warn!(
                            "{} is using a JVM with major version {jvm} which is newer than {l} that is supported by AWS \
                             Lambda. The compiled function code may not run in AWS Lambda unless the project has \
                             been configured to be compatible with Java {l} using {}.",
                            runtime_path.display(),
                            self.setting
                        );
                    }
                }
            }
            None => warn!(
                "{} failed to return a version string using the '-v' option. The workflow is unable to \
                 check that the version of the JVM used is compatible with AWS Lambda.",
                runtime_path.display()
            ),
        }
        Ok(runtime_path.to_path_buf())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copytree_include_filters_files_but_walks_dirs() {
        let t = tempfile::tempdir().unwrap();
        let (src, dst) = (t.path().join("s"), t.path().join("d"));
        fs::create_dir_all(src.join("classes/x")).unwrap();
        fs::write(src.join("a.jar"), "a").unwrap();
        fs::write(src.join("b.txt"), "b").unwrap();
        fs::write(src.join("classes/x/c.jar"), "c").unwrap();
        copytree_include(&src, &dst, &[], Some(jar_file_filter)).unwrap();
        assert!(dst.join("a.jar").is_file());
        assert!(!dst.join("b.txt").exists());
        assert!(dst.join("classes/x/c.jar").is_file());
        let dst2 = t.path().join("d2");
        copytree_include(&src, &dst2, &["classes".into()], Some(jar_file_filter)).unwrap();
        assert!(!dst2.join("classes").exists());
    }

    /// F3 (review r4): upstream `utils.copytree` replaces a symlinked destination by a real copy
    /// of its target, so the layer copy never writes into the shared dir the link points at.
    #[cfg(unix)]
    #[test]
    fn copytree_include_materialises_symlinked_destination() {
        let t = tempfile::tempdir().unwrap();
        let (src, art, shared) = (
            t.path().join("s"),
            t.path().join("art"),
            t.path().join("shared"),
        );
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&art).unwrap();
        fs::create_dir_all(&shared).unwrap();
        fs::write(src.join("a.jar"), "a").unwrap();
        fs::write(shared.join("old.jar"), "o").unwrap();
        std::os::unix::fs::symlink(&shared, art.join("lib")).unwrap();
        copytree_include(&src, &art.join("lib"), &[], Some(jar_file_filter)).unwrap();
        assert!(!is_symlink(&art.join("lib")));
        assert!(art.join("lib/a.jar").is_file());
        assert!(art.join("lib/old.jar").is_file());
        assert!(!shared.join("a.jar").exists());
    }

    #[test]
    fn move_dependencies_failure_is_action_failed() {
        let t = tempfile::tempdir().unwrap();
        let a = JavaMoveDependenciesAction {
            artifacts_dir: t.path().join("missing"),
            dependencies_dir: t.path().join("deps"),
        };
        assert!(matches!(a.execute(), Err(ActionError::Failed(_))));
    }
}
