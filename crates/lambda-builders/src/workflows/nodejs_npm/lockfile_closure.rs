//! A workspace member's production dependency closure from npm's hidden lockfile, without npm.
//! Upstream: `workflows/nodejs_npm/lockfile_closure.py` (replaces `npm ls` for the #933 narrowing).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use tracing::debug;

use crate::utils::realpath;

pub const MINIMUM_LOCKFILE_VERSION: i64 = 2;

pub fn hidden_lockfile_path(project_root: &Path) -> PathBuf {
    project_root.join("node_modules").join(".package-lock.json")
}

fn describes_the_installed_tree(project_root: &Path) -> bool {
    let m = |p: PathBuf| fs::metadata(p).and_then(|m| m.modified());
    match (
        m(hidden_lockfile_path(project_root)),
        m(project_root.join("node_modules")),
    ) {
        (Ok(hidden), Ok(tree)) => hidden >= tree,
        _ => false,
    }
}

type Packages = Map<String, Value>;

fn resolve_key(packages: &Packages, from_key: &str, name: &str) -> Option<String> {
    let mut prefix = from_key.to_string();
    loop {
        let candidate = if prefix.is_empty() {
            format!("node_modules/{name}")
        } else {
            format!("{prefix}/node_modules/{name}")
        };
        if packages.contains_key(&candidate) {
            return Some(candidate);
        }
        if prefix.is_empty() {
            return None;
        }
        prefix = match prefix.rsplit_once('/') {
            Some((head, _)) => head.to_string(),
            None => String::new(),
        };
        if let Some(stripped) = prefix.strip_suffix("/node_modules") {
            prefix = stripped.to_string();
        }
    }
}

fn join_slash(root: &Path, rel: &str) -> PathBuf {
    rel.split('/').fold(root.to_path_buf(), |p, s| p.join(s))
}

fn is_link(entry: &Value) -> Option<&str> {
    if entry.get("link").and_then(Value::as_bool).unwrap_or(false) {
        entry
            .get("resolved")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    } else {
        None
    }
}

fn entry_dir(project_root: &Path, key: &str, entry: &Value) -> PathBuf {
    if let Some(resolved) = is_link(entry) {
        return join_slash(project_root, resolved);
    }
    if key.is_empty() {
        project_root.to_path_buf()
    } else {
        join_slash(project_root, key)
    }
}

fn read_lock(path: &Path) -> Option<Value> {
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}

fn usable_packages(lock: &Value) -> Option<Packages> {
    let version = lock
        .get("lockfileVersion")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    if version >= MINIMUM_LOCKFILE_VERSION {
        lock.get("packages").and_then(Value::as_object).cloned()
    } else {
        None
    }
}

fn lockfile_packages(project_root: &Path) -> Option<Packages> {
    let candidates = [
        hidden_lockfile_path(project_root),
        project_root.join("npm-shrinkwrap.json"),
        project_root.join("package-lock.json"),
    ];
    candidates
        .iter()
        .filter_map(|p| read_lock(p))
        .find_map(|l| usable_packages(&l))
}

fn declared_dev_dependencies(dir: &Path) -> BTreeSet<String> {
    read_lock(&dir.join("package.json"))
        .and_then(|v| {
            v.get("devDependencies")
                .and_then(Value::as_object)
                .map(|m| m.keys().cloned().collect())
        })
        .unwrap_or_default()
}

/// What is installed only for development, as `(real directories, package names)`.
pub fn dev_packages(
    project_root: &Path,
    install_dir: &Path,
) -> (BTreeSet<PathBuf>, BTreeSet<String>) {
    if let Some(packages) = lockfile_packages(project_root) {
        let dirs = packages
            .iter()
            .filter(|(k, e)| {
                !k.is_empty() && e.get("dev").and_then(Value::as_bool).unwrap_or(false)
            })
            .map(|(k, e)| realpath(&entry_dir(project_root, k, e)))
            .collect();
        return (dirs, BTreeSet::new());
    }
    debug!(
        "NODEJS no usable lockfile under {}; excluding only the manifests' own dev dependencies",
        project_root.display()
    );
    let mut names = declared_dev_dependencies(project_root);
    names.extend(declared_dev_dependencies(install_dir));
    (BTreeSet::new(), names)
}

/// The production closure of `install_dir` as absolute directories (sorted, including the project
/// root and install dir themselves, as `npm ls --parseable` prints them); `None` when the hidden
/// lockfile cannot answer.
pub fn production_closure(project_root: &Path, install_dir: &Path) -> Option<Vec<PathBuf>> {
    if !describes_the_installed_tree(project_root) {
        debug!(
            "NODEJS no current hidden lockfile under {}; asking npm instead",
            project_root.display()
        );
        return None;
    }
    let lock = read_lock(&hidden_lockfile_path(project_root))?;
    let packages = usable_packages(&lock)?;
    let root = realpath(project_root);
    let install_real = realpath(install_dir);
    let rel = install_real
        .strip_prefix(&root)
        .ok()?
        .to_string_lossy()
        .replace('\\', "/");
    let start = rel;
    if !packages.contains_key(&start) {
        return None;
    }
    let deps_of = |key: &str| -> BTreeMap<String, Value> {
        let mut entry = packages.get(key).cloned().unwrap_or(Value::Null);
        if let Some(resolved) = is_link(&entry) {
            if let Some(src) = packages.get(resolved) {
                entry = src.clone();
            }
        }
        let mut out = BTreeMap::new();
        for field in ["dependencies", "optionalDependencies", "peerDependencies"] {
            if let Some(m) = entry.get(field).and_then(Value::as_object) {
                for (k, v) in m {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
        out
    };
    let mut found: BTreeSet<String> = BTreeSet::new();
    let mut stack = vec![start];
    while let Some(key) = stack.pop() {
        for name in deps_of(&key).keys() {
            let Some(resolved) = resolve_key(&packages, &key, name) else {
                continue;
            };
            if found.contains(&resolved) {
                continue;
            }
            let entry = &packages[&resolved];
            if entry.get("dev").and_then(Value::as_bool).unwrap_or(false) {
                continue;
            }
            found.insert(resolved.clone());
            match is_link(entry) {
                Some(src) => stack.push(src.to_string()),
                None => stack.push(resolved),
            }
        }
    }
    let mut dirs: BTreeSet<PathBuf> = BTreeSet::new();
    for key in &found {
        let d = entry_dir(&root, key, &packages[key]);
        if d.is_dir() {
            dirs.insert(d);
        } else {
            debug!("NODEJS lockfile lists {key} but it is not installed; leaving it out");
        }
    }
    dirs.insert(root);
    dirs.insert(install_real);
    Some(dirs.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(p: &Path, v: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, v).unwrap();
    }

    #[test]
    fn resolve_key_walks_up_like_node() {
        let p: Packages = serde_json::from_str(
            r#"{"node_modules/a":{},"node_modules/b/node_modules/a":{},"node_modules/c":{}}"#,
        )
        .unwrap();
        assert_eq!(
            resolve_key(&p, "node_modules/b", "a").as_deref(),
            Some("node_modules/b/node_modules/a")
        );
        assert_eq!(
            resolve_key(&p, "node_modules/b/node_modules/a", "c").as_deref(),
            Some("node_modules/c")
        );
        assert_eq!(
            resolve_key(&p, "endpoints/fn", "a").as_deref(),
            Some("node_modules/a")
        );
        assert_eq!(resolve_key(&p, "", "zzz"), None);
    }

    #[test]
    fn closure_follows_workspace_links_and_skips_dev_and_siblings() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        for d in [
            "endpoints/fn",
            "endpoints/other",
            "packages/shared",
            "node_modules/mrp",
            "node_modules/ms",
            "node_modules/devtool",
        ] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        let lock = r#"{"lockfileVersion":3,"packages":{
            "":{"workspaces":["endpoints/*","packages/*"]},
            "endpoints/fn":{"dependencies":{"mrp":"^1","@x/shared":"*"},"devDependencies":{"devtool":"*"}},
            "endpoints/other":{"dependencies":{"ms":"*"}},
            "packages/shared":{"dependencies":{}},
            "node_modules/@x/shared":{"link":true,"resolved":"packages/shared"},
            "node_modules/mrp":{},
            "node_modules/ms":{},
            "node_modules/devtool":{"dev":true}}}"#;
        // tree first, then the hidden lockfile: hidden mtime >= tree mtime
        write(&hidden_lockfile_path(root), lock);
        let got = production_closure(root, &root.join("endpoints/fn")).unwrap();
        let rr = realpath(root);
        let rel: Vec<String> = got
            .iter()
            .map(|p| p.strip_prefix(&rr).unwrap().display().to_string())
            .collect();
        assert_eq!(
            rel,
            vec!["", "endpoints/fn", "node_modules/mrp", "packages/shared"]
        );
        let (dev_dirs, _) = dev_packages(root, &root.join("endpoints/fn"));
        assert!(dev_dirs.contains(&realpath(&root.join("node_modules/devtool"))));
    }

    #[test]
    fn v1_or_missing_lockfile_defers_to_npm() {
        let t = tempfile::tempdir().unwrap();
        assert!(production_closure(t.path(), t.path()).is_none());
        write(
            &hidden_lockfile_path(t.path()),
            r#"{"lockfileVersion":1,"dependencies":{}}"#,
        );
        assert!(production_closure(t.path(), t.path()).is_none());
        write(
            &t.path().join("package.json"),
            r#"{"devDependencies":{"jest":"*"}}"#,
        );
        let (_, names) = dev_packages(t.path(), t.path());
        assert!(names.contains("jest"));
    }
}
