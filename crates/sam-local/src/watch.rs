//! Warm-container code watching (`samcli/lib/utils/file_observer.py`'s
//! `LambdaFunctionObserver`, `RefreshableSamFunctionProvider`'s template observer and
//! `WarmLambdaRuntime._on_code_change`).
//!
//! With `--warm-containers` and without `--no-watch`, upstream watches each warm function's
//! code (ZIP: the code directory and its local layers; Image: the image) and every stack
//! template. A function whose code changed loses its warm container at once; the next
//! invoke creates a new one. A changed template is reloaded at the next invoke.
//!
//! shortcut: polling (every [`POLL`]) instead of inotify/watchdog events; a change is seen
//! up to one poll later. Like upstream, a path counts as changed only when its content
//! checksum changes (a touch alone does not), and the checksum is only computed when a
//! file's size or mtime moved.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bollard::Docker;
use sha2::{Digest, Sha256};

/// How often watched paths and images are checked.
pub const POLL: Duration = Duration::from_millis(500);

/// One path's state: a cheap fingerprint (names, sizes, mtimes) and the content checksum.
#[derive(Clone, Default, PartialEq, Eq)]
struct PathState {
    fingerprint: Option<Vec<u8>>,
    checksum: Option<Vec<u8>>,
}

impl PathState {
    fn of(path: &Path) -> Self {
        let fingerprint = fingerprint(path);
        let checksum = fingerprint.as_ref().and_then(|_| checksum(path));
        PathState {
            fingerprint,
            checksum,
        }
    }

    /// Re-read `path`; whether its content changed (`calculate_checksum` differs).
    fn changed(&mut self, path: &Path) -> bool {
        let fp = fingerprint(path);
        if fp == self.fingerprint {
            return false;
        }
        self.fingerprint = fp;
        let sum = self.fingerprint.as_ref().and_then(|_| checksum(path));
        // A path that vanished (no checksum) is not reported, as upstream's
        // `if new_checksum and new_checksum != ...`.
        if sum.is_none() || sum == self.checksum {
            if sum.is_none() {
                tracing::debug!("the path {} content does not change", path.display());
            }
            return false;
        }
        self.checksum = sum;
        true
    }
}

/// What a warm function is watched for.
enum Source {
    /// ZIP: code directory plus local layer directories.
    Paths(Vec<(PathBuf, PathState)>),
    /// Image: the image reference and the id it had.
    Image { uri: String, id: Option<String> },
}

struct Watched {
    container_id: String,
    source: Source,
}

#[derive(Default)]
struct State {
    functions: HashMap<String, Watched>,
    /// Functions whose container the watcher removed; the runner forgets them.
    stale: HashSet<String>,
    templates: Vec<(PathBuf, PathState)>,
    templates_changed: bool,
}

/// The background watcher of one runner. Dropping it stops the polling.
pub struct Watcher {
    state: Arc<Mutex<State>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Watcher {
    /// Start polling. `shutdown_event` is `--shutdown`: removed containers get `docker stop`
    /// first.
    pub fn start(docker: Docker, shutdown_event: bool) -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let s = state.clone();
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(POLL).await;
                poll(&s, &docker, shutdown_event).await;
            }
        });
        Watcher { state, task }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `RefreshableSamFunctionProvider._watch_stack_templates`.
    pub fn watch_templates(&self, locations: &[PathBuf]) {
        let states: Vec<_> = locations
            .iter()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| (p.clone(), PathState::of(p)))
            .collect();
        let mut st = self.lock();
        st.templates = states;
        st.templates_changed = false;
    }

    /// A template changed since the last call (the provider must be reloaded).
    pub fn take_templates_changed(&self) -> bool {
        std::mem::take(&mut self.lock().templates_changed)
    }

    /// `LambdaFunctionObserver.watch` for a ZIP function's code paths.
    pub fn watch_paths(&self, full_path: &str, container_id: &str, paths: Vec<PathBuf>) {
        let source = Source::Paths(
            paths
                .into_iter()
                .map(|p| {
                    let s = PathState::of(&p);
                    (p, s)
                })
                .collect(),
        );
        self.insert(full_path, container_id, source);
    }

    /// `LambdaFunctionObserver.watch` for an Image function.
    pub fn watch_image(&self, full_path: &str, container_id: &str, uri: &str, id: Option<String>) {
        let source = Source::Image {
            uri: uri.to_owned(),
            id,
        };
        self.insert(full_path, container_id, source);
    }

    fn insert(&self, full_path: &str, container_id: &str, source: Source) {
        let mut st = self.lock();
        st.stale.remove(full_path);
        st.functions.insert(
            full_path.to_owned(),
            Watched {
                container_id: container_id.to_owned(),
                source,
            },
        );
    }

    /// `unwatch` (the runner removed the container itself).
    pub fn unwatch(&self, full_path: &str) {
        let mut st = self.lock();
        st.functions.remove(full_path);
        st.stale.remove(full_path);
    }

    /// The functions whose warm container the watcher removed since the last call.
    pub fn take_stale(&self) -> Vec<String> {
        self.lock().stale.drain().collect()
    }
}

async fn poll(state: &Arc<Mutex<State>>, docker: &Docker, shutdown_event: bool) {
    // Image ids first (async), outside the lock.
    let images: Vec<(String, String)> = {
        let st = state.lock().unwrap_or_else(|e| e.into_inner());
        st.functions
            .iter()
            .filter_map(|(k, w)| match &w.source {
                Source::Image { uri, .. } => Some((k.clone(), uri.clone())),
                Source::Paths(_) => None,
            })
            .collect()
    };
    let mut image_ids = HashMap::new();
    for (k, uri) in images {
        image_ids.insert(k, image_id(docker, &uri).await);
    }
    let s = state.clone();
    let removed = tokio::task::spawn_blocking(move || {
        let mut st = s.lock().unwrap_or_else(|e| e.into_inner());
        scan(&mut st, &image_ids)
    })
    .await
    .unwrap_or_default();
    for id in removed {
        let docker = docker.clone();
        if shutdown_event {
            let _ = docker
                .stop_container(
                    &id,
                    Some(bollard::query_parameters::StopContainerOptions {
                        t: Some(3),
                        ..Default::default()
                    }),
                )
                .await;
        }
        let _ = crate::docker::remove(&docker, &id).await;
    }
}

/// One pass over the watched templates and functions; the container ids to remove.
fn scan(st: &mut State, image_ids: &HashMap<String, Option<String>>) -> Vec<String> {
    if !st.templates_changed {
        let changed: Vec<String> = st
            .templates
            .iter_mut()
            .filter_map(|(p, s)| s.changed(p).then(|| p.display().to_string()))
            .collect();
        if !changed.is_empty() {
            tracing::info!(
                "A change got detected in the templates {}. Mark templates as changed to be reloaded in the next invoke",
                changed.join(", ")
            );
            st.templates_changed = true;
        }
    }
    let mut changed = Vec::new();
    for (name, w) in st.functions.iter_mut() {
        let hit = match &mut w.source {
            Source::Paths(paths) => {
                // Every path is re-read (not short-circuited) so each keeps its state.
                paths
                    .iter_mut()
                    .fold(false, |acc, (p, s)| s.changed(p) | acc)
            }
            Source::Image { id, .. } => match image_ids.get(name) {
                Some(new) if new.is_some() && new != id => {
                    *id = new.clone();
                    true
                }
                _ => false,
            },
        };
        if hit {
            changed.push(name.clone());
        }
    }
    let mut removed = Vec::new();
    for name in changed {
        let Some(w) = st.functions.remove(&name) else {
            continue;
        };
        let resource = match &w.source {
            Source::Paths(_) => "source code".to_owned(),
            Source::Image { uri, .. } => format!("{uri} image"),
        };
        tracing::info!(
            "Lambda Function '{name}' {resource} has been changed, terminate its warm container. The new container will be created in lazy mode"
        );
        st.stale.insert(name);
        removed.push(w.container_id);
    }
    removed
}

async fn image_id(docker: &Docker, uri: &str) -> Option<String> {
    docker.inspect_image(uri).await.ok().and_then(|i| i.id)
}

/// Names, sizes and mtimes under `path` (sorted); `None` when it does not exist.
fn fingerprint(path: &Path) -> Option<Vec<u8>> {
    let meta = std::fs::metadata(path).ok()?;
    let mut out = Vec::new();
    let mut push = |rel: &Path, m: &std::fs::Metadata| {
        out.extend_from_slice(rel.to_string_lossy().as_bytes());
        out.push(0);
        out.extend_from_slice(&m.len().to_le_bytes());
        let mtime = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        out.extend_from_slice(&mtime.to_le_bytes());
    };
    if meta.is_dir() {
        for (rel, m) in walk(path) {
            push(&rel, &m);
        }
    } else {
        push(Path::new(""), &meta);
    }
    Some(out)
}

/// `calculate_checksum`: a file's or a directory's content (relative names included).
fn checksum(path: &Path) -> Option<Vec<u8>> {
    let meta = std::fs::metadata(path).ok()?;
    let mut h = Sha256::new();
    if meta.is_dir() {
        for (rel, m) in walk(path) {
            h.update(rel.to_string_lossy().as_bytes());
            h.update([0]);
            if m.is_file() {
                h.update(std::fs::read(path.join(&rel)).ok()?);
            }
            h.update([0]);
        }
    } else {
        h.update(std::fs::read(path).ok()?);
    }
    Some(h.finalize().to_vec())
}

/// Every entry under `root` (symlinks followed, as `dir_checksum`), sorted by relative path.
fn walk(root: &Path) -> Vec<(PathBuf, std::fs::Metadata)> {
    let mut out = Vec::new();
    let mut stack = vec![PathBuf::new()];
    let mut seen = HashSet::new();
    while let Some(rel) = stack.pop() {
        let dir = root.join(&rel);
        if let Ok(real) = std::fs::canonicalize(&dir) {
            if !seen.insert(real) {
                continue;
            }
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let r = rel.join(e.file_name());
            let Ok(m) = std::fs::metadata(e.path()) else {
                continue;
            };
            if m.is_dir() {
                stack.push(r.clone());
            }
            out.push((r, m));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_changes_are_seen_and_touches_are_not() {
        let dir = tempfile::tempdir().unwrap();
        let code = dir.path().join("code");
        std::fs::create_dir_all(code.join("sub")).unwrap();
        std::fs::write(code.join("sub/app.py"), "a = 1\n").unwrap();
        let template = dir.path().join("template.yaml");
        std::fs::write(&template, "Resources: {}\n").unwrap();
        let mut st = State {
            templates: vec![(template.clone(), PathState::of(&template))],
            ..Default::default()
        };
        st.functions.insert(
            "Fn".into(),
            Watched {
                container_id: "c1".into(),
                source: Source::Paths(vec![(code.clone(), PathState::of(&code))]),
            },
        );
        let none = HashMap::new();
        assert!(scan(&mut st, &none).is_empty());

        // Same content, new mtime: no change.
        let f = std::fs::File::options()
            .write(true)
            .open(code.join("sub/app.py"))
            .unwrap();
        f.set_modified(std::time::SystemTime::now() + Duration::from_secs(5))
            .unwrap();
        assert!(scan(&mut st, &none).is_empty());

        std::fs::write(code.join("sub/app.py"), "a = 2\n").unwrap();
        assert_eq!(scan(&mut st, &none), vec!["c1".to_string()]);
        assert!(st.stale.contains("Fn") && st.functions.is_empty());
        assert!(!st.templates_changed);

        std::fs::write(&template, "Resources: {X: 1}\n").unwrap();
        assert!(scan(&mut st, &none).is_empty());
        assert!(st.templates_changed);
    }

    #[test]
    fn image_id_changes_are_seen() {
        let mut st = State::default();
        st.functions.insert(
            "Img".into(),
            Watched {
                container_id: "c2".into(),
                source: Source::Image {
                    uri: "m2:latest".into(),
                    id: Some("sha256:a".into()),
                },
            },
        );
        let same = HashMap::from([("Img".to_string(), Some("sha256:a".to_string()))]);
        assert!(scan(&mut st, &same).is_empty());
        let gone = HashMap::from([("Img".to_string(), None)]);
        assert!(scan(&mut st, &gone).is_empty());
        let new = HashMap::from([("Img".to_string(), Some("sha256:b".to_string()))]);
        assert_eq!(scan(&mut st, &new), vec!["c2".to_string()]);
    }
}
