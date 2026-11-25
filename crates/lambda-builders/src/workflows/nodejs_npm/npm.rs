//! `SubprocessNpm`. Upstream: `workflows/nodejs_npm/npm.py`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use tracing::debug;

use crate::LambdaBuilderError;

/// Runs `npm` (`npm.cmd` on Windows) and caches `npm prefix` answers per directory.
#[derive(Debug, Default)]
pub struct SubprocessNpm {
    pub npm_exe: Option<PathBuf>,
    project_root_cache: Mutex<HashMap<PathBuf, Option<PathBuf>>>,
}

impl SubprocessNpm {
    pub fn new() -> Self {
        Self::default()
    }

    fn exe(&self) -> PathBuf {
        self.npm_exe
            .clone()
            .unwrap_or_else(|| PathBuf::from(if cfg!(windows) { "npm.cmd" } else { "npm" }))
    }

    /// Run npm; stdout (stripped) on success, `NpmExecutionError(stderr)` otherwise.
    pub fn run(&self, args: &[&str], cwd: Option<&Path>) -> Result<String, LambdaBuilderError> {
        let mut cmd = Command::new(self.exe());
        cmd.args(args);
        if let Some(c) = cwd {
            cmd.current_dir(c);
        }
        debug!("executing NPM: {:?} {:?}", self.exe(), args);
        let out = cmd.output().map_err(|e| LambdaBuilderError::NpmExecution {
            message: e.to_string(),
        })?;
        if !out.status.success() {
            return Err(LambdaBuilderError::NpmExecution {
                message: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// `npm prefix` in `cwd`: the workspace root for a workspace member, else the directory itself.
    pub fn resolve_project_root(&self, cwd: &Path) -> Option<PathBuf> {
        let mut cache = self.project_root_cache.lock().expect("cache lock");
        cache
            .entry(cwd.to_path_buf())
            .or_insert_with(|| match self.run(&["prefix"], Some(cwd)) {
                Ok(s) => Some(PathBuf::from(s.trim())),
                Err(e) => {
                    debug!(
                        "NODEJS could not resolve the npm project root of {}: {e}",
                        cwd.display()
                    );
                    None
                }
            })
            .clone()
    }

    /// `npm ls --all --parseable --omit=dev`: every resolved production package directory.
    pub fn resolve_dependency_closure(&self, cwd: &Path) -> Option<Vec<PathBuf>> {
        match self.run(&["ls", "--all", "--parseable", "--omit=dev"], Some(cwd)) {
            Ok(out) => Some(
                out.lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(PathBuf::from)
                    .collect(),
            ),
            Err(e) => {
                debug!(
                    "NODEJS could not resolve the dependency closure of {}: {e}",
                    cwd.display()
                );
                None
            }
        }
    }
}
