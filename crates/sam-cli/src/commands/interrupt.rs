//! SIGINT / SIGTERM during `sam build --use-container` and at click prompts. Upstream
//! removes the build container in a `finally` (`app_builder.py`
//! `_build_function_on_container`), which runs on `KeyboardInterrupt`, and click then prints
//! `Aborted!` (exit 1); a `KeyboardInterrupt` at a prompt is click's `Abort` (`Aborted!`,
//! exit 1, after a newline on stdout for a hidden prompt).
//!
//! The first container build or prompt in [`super::prompt`] starts one watcher thread for
//! the rest of the process. Every
//! live build container and its `--mount-with WRITE` `tmp-<uuid>` dir is registered here
//! while it exists; on a signal the watcher removes all of them, then exits: SIGINT as
//! click's `Abort` (a newline and `Aborted!` on stderr, exit 1), SIGTERM with 143 (Python
//! dies on SIGTERM without cleaning up; sam-rs cleans up first).
//!
//! shortcut: the watcher exits the process, so in-process temp dirs of other definitions
//! still building under `--parallel` are not dropped. A signal between `create_container`
//! returning and [`register_container`] leaks that one container.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Mutex, Once};

use bollard::query_parameters::RemoveContainerOptions;

/// What is reading stdin: 0 nothing, 1 a prompt, 2 a hidden prompt.
static PROMPTING: AtomicU8 = AtomicU8::new(0);

/// Mark a prompt (`hidden`: `hide_input`) as reading stdin until the guard drops.
pub fn prompting(hidden: bool) -> PromptGuard {
    PROMPTING.store(if hidden { 2 } else { 1 }, Ordering::SeqCst);
    PromptGuard
}

pub struct PromptGuard;

impl Drop for PromptGuard {
    fn drop(&mut self) {
        PROMPTING.store(0, Ordering::SeqCst);
    }
}

/// Set by the watcher before it cleans up.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

/// After a signal, a build thread stops here (it would otherwise report the container it
/// lost as a failed build); the watcher removes everything and exits the process.
pub fn park_if_interrupted() {
    while INTERRUPTED.load(Ordering::SeqCst) {
        std::thread::park();
    }
}

#[derive(Default)]
struct Live {
    containers: Vec<String>,
    dirs: Vec<PathBuf>,
}

static LIVE: Mutex<Live> = Mutex::new(Live {
    containers: Vec::new(),
    dirs: Vec::new(),
});

fn live() -> std::sync::MutexGuard<'static, Live> {
    LIVE.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn register_container(id: &str) {
    live().containers.push(id.to_owned());
}

pub fn unregister_container(id: &str) {
    live().containers.retain(|c| c != id);
}

pub fn register_dir(d: &std::path::Path) {
    live().dirs.push(d.to_owned());
}

pub fn unregister_dir(d: &std::path::Path) {
    live().dirs.retain(|x| x != d);
}

/// Start the watcher (once) and return when its signal handlers are installed, so a
/// signal from here on is seen by it.
pub fn ensure_watcher() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
        let spawned = std::thread::Builder::new()
            .name("sam-build-interrupt".into())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    let _ = ready_tx.send(());
                    return;
                };
                rt.block_on(watch(ready_tx));
            });
        if spawned.is_ok() {
            let _ = ready_rx.recv();
        }
    });
}

async fn watch(ready: std::sync::mpsc::Sender<()>) {
    #[cfg(unix)]
    let sig = {
        use tokio::signal::unix::{signal, SignalKind};
        let (Ok(mut int), Ok(mut term)) = (
            signal(SignalKind::interrupt()),
            signal(SignalKind::terminate()),
        ) else {
            let _ = ready.send(());
            return;
        };
        let _ = ready.send(());
        tokio::select! {
            _ = int.recv() => Signal::Int,
            _ = term.recv() => Signal::Term,
        }
    };
    #[cfg(not(unix))]
    let sig = {
        let _ = ready.send(());
        if tokio::signal::ctrl_c().await.is_err() {
            return;
        }
        Signal::Int
    };
    INTERRUPTED.store(true, Ordering::SeqCst);
    cleanup().await;
    match sig {
        Signal::Int => {
            use std::io::Write;
            match PROMPTING.load(Ordering::SeqCst) {
                0 => eprintln!(),
                2 => println!(),
                _ => {}
            }
            let _ = std::io::stdout().flush();
            eprintln!("Aborted!");
            std::process::exit(1);
        }
        Signal::Term => std::process::exit(143),
    }
}

enum Signal {
    Int,
    Term,
}

/// Remove every registered container (`force`, as `Container.delete`) and dir.
async fn cleanup() {
    let (containers, dirs) = {
        let mut l = live();
        (
            std::mem::take(&mut l.containers),
            std::mem::take(&mut l.dirs),
        )
    };
    if !containers.is_empty() {
        // The runtime the containers were created on (Docker or Finch).
        if let Ok(docker) = sam_local::docker::connect_existing() {
            for id in containers {
                let _ = docker
                    .remove_container(
                        &id,
                        Some(RemoveContainerOptions {
                            force: true,
                            ..Default::default()
                        }),
                    )
                    .await;
            }
        }
    }
    for d in dirs {
        let _ = std::fs::remove_dir_all(d);
    }
}
