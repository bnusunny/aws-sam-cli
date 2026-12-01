//! r14: what a cold container prints while it is torn down comes after the invoke's closing
//! newline, as upstream (`Container.wait_for_result` writes it, container.py:640, before
//! `LambdaRuntime._on_invoke_done` removes the container). Under load the RIE's runtime
//! prints `Failed to get next invocation` while `docker rm -f` kills it; sam-rs used to put
//! that line before the newline.
//!
//! The race is made deterministic: the handler leaves a thread that prints a line 1 s after
//! the response, and this test's Docker socket proxy holds every `DELETE /containers/...` and
//! `POST /containers/.../stop` for 3 s, so the line always arrives while the teardown is
//! pending. The proxy also hands the log stream on 500 ms late, so the REPORT line always
//! reaches sam-rs after the invoke's response: the newline must wait for it, with and without
//! `--shutdown` (stop, then remove). Own test binary: it sets `DOCKER_HOST` for the process.

mod common;

use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use common::{app, lambda_containers, ready};
use sam_local::LocalInvokeOptions;

const LATE: &str = "R14-LINE-PRINTED-DURING-TEARDOWN";
const TEARDOWN_HOLD: Duration = Duration::from_secs(3);

/// How late the proxy hands the container's log stream on, so the REPORT line reaches sam-rs
/// well after the invoke's HTTP response (which does not pass through Docker).
const LOG_LAG: Duration = Duration::from_millis(500);

/// Forward `listener` to the daemon at `daemon`, holding each container stop and removal and
/// delaying the attach (log) stream by [`LOG_LAG`], order kept.
fn delaying_proxy(listener: UnixListener, daemon: PathBuf) {
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let Ok(upstream) = UnixStream::connect(&daemon) else {
                continue;
            };
            let (mut c_rd, mut u_wr) = (client.try_clone().unwrap(), upstream.try_clone().unwrap());
            let (mut u_rd, mut c_wr) = (upstream, client);
            let attach = Arc::new(AtomicBool::new(false));
            let seen = attach.clone();
            std::thread::spawn(move || {
                let mut buf = vec![0u8; 64 * 1024];
                while let Ok(n) = c_rd.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let chunk = &buf[..n];
                    let head = chunk.split(|&b| b == b'\n').next().unwrap_or_default();
                    let has = |s: &[u8]| head.windows(s.len()).any(|w| w == s);
                    if has(b"/containers/") {
                        if has(b"/attach?") {
                            seen.store(true, Ordering::SeqCst);
                        }
                        if head.starts_with(b"DELETE ") || has(b"/stop?") || has(b"/stop ") {
                            std::thread::sleep(TEARDOWN_HOLD);
                        }
                    }
                    if u_wr.write_all(chunk).is_err() {
                        break;
                    }
                }
                let _ = u_wr.shutdown(std::net::Shutdown::Write);
            });
            let (tx, rx) = mpsc::channel::<(Instant, Vec<u8>)>();
            std::thread::spawn(move || {
                let mut buf = vec![0u8; 64 * 1024];
                while let Ok(n) = u_rd.read(&mut buf) {
                    if n == 0 || tx.send((Instant::now(), buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
            });
            std::thread::spawn(move || {
                for (at, chunk) in rx {
                    if attach.load(Ordering::SeqCst) {
                        std::thread::sleep(
                            (at + LOG_LAG).saturating_duration_since(Instant::now()),
                        );
                    }
                    if c_wr.write_all(&chunk).is_err() {
                        break;
                    }
                }
                let _ = c_wr.shutdown(std::net::Shutdown::Write);
            });
        }
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn teardown_output_follows_the_invoke_newline() {
    let Some(rie) = ready().await else { return };
    let daemon = match std::env::var("DOCKER_HOST").ok().filter(|h| !h.is_empty()) {
        Some(h) => PathBuf::from(h.strip_prefix("unix://").expect("unix DOCKER_HOST")),
        None => PathBuf::from("/var/run/docker.sock"),
    };
    let docker = bollard::Docker::connect_with_local_defaults().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let sock_dir = tempfile::Builder::new()
        .prefix("r14-dp-")
        .tempdir_in("/tmp")
        .unwrap();
    let sock = sock_dir.path().join("docker.sock");
    delaying_proxy(UnixListener::bind(&sock).unwrap(), daemon);
    // This binary's only test; set before the product creates its Docker client.
    std::env::set_var("DOCKER_HOST", format!("unix://{}", sock.display()));

    let t = app(
        tmp.path(),
        "TeardownFn",
        &format!(
            "import threading, time\n\
             def late():\n    time.sleep(1)\n    print('{LATE}', flush=True)\n\
             def handler(event, context):\n    threading.Thread(target=late).start()\n    return 1\n"
        ),
        10,
    );
    let before = lambda_containers(&docker, "TeardownFn").await;
    for shutdown in [false, true] {
        let log = tmp.path().join(format!("log-{shutdown}.txt"));
        let out = sam_local::local_invoke(LocalInvokeOptions {
            template_file: t.clone(),
            skip_pull_image: true,
            rie_dir: rie.clone(),
            log_file: Some(log.clone()),
            shutdown,
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(out.stdout, b"1");
        let text = std::fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = text.split('\n').collect();
        let report = lines
            .iter()
            .position(|l| l.starts_with("REPORT RequestId:"))
            .unwrap_or_else(|| panic!("no REPORT line (shutdown {shutdown}):\n{text}"));
        let late = lines
            .iter()
            .position(|l| *l == LATE)
            .unwrap_or_else(|| panic!("no teardown line (shutdown {shutdown}):\n{text}"));
        assert_eq!(
            (lines[report + 1], late),
            ("", report + 2),
            "shutdown {shutdown}: the invoke's newline must come right after REPORT, before the teardown output:\n{text}"
        );
    }
    let leaked: Vec<String> = lambda_containers(&docker, "TeardownFn")
        .await
        .into_iter()
        .filter(|i| !before.contains(i))
        .collect();
    assert!(leaked.is_empty(), "cold container removed: {leaked:?}");
}
