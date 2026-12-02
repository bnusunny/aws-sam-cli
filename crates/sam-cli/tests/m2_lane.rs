//! r16 fix pass: the M2 harness's pool/lane invariant. A case that is neither a Docker nor a
//! Finch case may run in `m2 check`'s parallel pool, so it must never reach a real container
//! daemon: its `DOCKER_HOST` is a ping-only endpoint, and any other request fails the case.
//!
//! The "side" here is a shell script standing in for sam-rs (`Side::Rust { bin }` runs any
//! executable), so the test sees exactly which endpoint a case's child is given.

#[path = "m2/harness.rs"]
mod harness;

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

/// A non-container case in a temp dir whose side is `script` (a `/bin/sh` body).
fn script_case(
    script: &str,
    spec: serde_json::Value,
) -> (tempfile::TempDir, harness::Case, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("input")).unwrap();
    let bin = dir.path().join("side.sh");
    std::fs::write(&bin, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let case = harness::Case {
        id: "local-invoke/lane-probe".into(),
        command: "local invoke".into(),
        dir: dir.path().to_owned(),
        spec,
    };
    (dir, case, bin)
}

const PROBE: &str = r#"echo "DOCKER_HOST=$DOCKER_HOST"
sock=${DOCKER_HOST#unix://}
printf 'ping=%s\n' "$(curl -s --max-time 10 --unix-socket "$sock" http://d/_ping)"
if [ -n "$M2_PROBE" ]; then
  printf 'probe=%s\n' "$(curl -s -o /dev/null -w '%{http_code}' --max-time 10 --unix-socket "$sock" "http://d$M2_PROBE")"
fi"#;

/// F1: a pool case's child gets its own ping-only endpoint, never the host's daemon socket,
/// and a ping there succeeds (so commands get past runtime selection as before).
#[test]
fn pool_case_gets_a_ping_only_endpoint_not_the_real_socket() {
    let (_d, case, bin) = script_case(PROBE, serde_json::json!({"args": []}));
    assert!(!case.daemon_lane());
    let v = harness::run_case(&case, &harness::Side::Rust { bin }).expect("a ping is allowed");
    let out = v["stdout"].as_str().unwrap();
    let host = out
        .lines()
        .find_map(|l| l.strip_prefix("DOCKER_HOST="))
        .unwrap();
    assert!(host.starts_with("unix:///tmp/m2-dp-"), "{out}");
    let real = std::env::var("DOCKER_HOST").unwrap_or_default();
    assert!(
        host != "unix:///var/run/docker.sock" && (real.is_empty() || host != real),
        "{out}"
    );
    assert!(out.contains("ping=OK"), "{out}");
}

/// F1: any request past `/_ping` (even a read-only listing) fails the case and names it.
#[test]
fn pool_case_reaching_the_daemon_fails() {
    let (_d, case, bin) = script_case(
        PROBE,
        serde_json::json!({"args": [], "env": {"M2_PROBE": "/v1.44/containers/json"}}),
    );
    let e = harness::run_case(&case, &harness::Side::Rust { bin }).unwrap_err();
    assert!(
        e.contains("not a Docker or Finch case, but the run reached the container daemon"),
        "{e}"
    );
    assert!(e.contains("GET /v1.44/containers/json"), "{e}");
}

/// F1: a case's own dead `DOCKER_HOST` in `<CASE>` still wins (runtime-not-found cases).
#[test]
fn case_env_docker_host_in_case_dir_still_wins() {
    let (_d, case, bin) = script_case(
        "echo \"DOCKER_HOST=$DOCKER_HOST\"",
        serde_json::json!({"args": [], "env": {"DOCKER_HOST": "unix://<CASE>/no-docker.sock"}}),
    );
    let v = harness::run_case(&case, &harness::Side::Rust { bin }).unwrap();
    assert_eq!(
        v["stdout"].as_str().unwrap().trim(),
        "DOCKER_HOST=unix://<CASE>/no-docker.sock"
    );
}

/// F2: a daemon-driving key nested under another (`server.count_containers`) puts a case on
/// the serial daemon lane, as the top-level ones do.
#[test]
fn nested_daemon_keys_put_a_case_on_the_lane() {
    let case = |spec: serde_json::Value| harness::Case {
        id: "local-start-api/lane-probe".into(),
        command: "local start-api".into(),
        dir: PathBuf::from("/nonexistent"),
        spec,
    };
    let nested = serde_json::json!({"server": {"count_containers": true, "requests": []}});
    assert!(case(nested).daemon_lane());
    assert!(case(serde_json::json!({"check_leftovers": true})).daemon_lane());
    assert!(case(serde_json::json!({"docker": true})).daemon_lane());
    assert!(!case(serde_json::json!({"server": {"requests": []}})).daemon_lane());
    assert!(!case(serde_json::json!({"count_containers": true})).daemon_lane());
}

/// F3: a failed `docker rm` is an error, not ignored, after one retry.
#[test]
fn emulator_removal_reports_a_failed_rm() {
    let calls = std::cell::RefCell::new(Vec::new());
    let cli = |a: &[&str]| -> Result<String, String> {
        calls.borrow_mut().push(a.join(" "));
        match a[0] {
            "rm" => Err("Error response from daemon: device or resource busy".into()),
            _ => Ok("0123abcd\n".into()),
        }
    };
    let e =
        harness::remove_container_until_gone("emu", &cli, std::time::Duration::ZERO).unwrap_err();
    assert!(
        e.contains("still exists") && e.contains("resource busy"),
        "{e}"
    );
    let rms = calls
        .borrow()
        .iter()
        .filter(|c| c.starts_with("rm "))
        .count();
    assert_eq!(rms, 2);
}

/// F3: a container still there after a successful rm (a create the daemon was still
/// landing, as in ser1) is removed by the retry; an absent one is success.
#[test]
fn emulator_removal_retries_a_container_that_reappears() {
    let ps = std::cell::Cell::new(0);
    let cli = |a: &[&str]| -> Result<String, String> {
        match a[0] {
            "rm" => Err("Error response from daemon: No such container: emu".into()),
            _ => {
                ps.set(ps.get() + 1);
                Ok(if ps.get() == 1 { "0123abcd\n" } else { "" }.into())
            }
        }
    };
    harness::remove_container_until_gone("emu", &cli, std::time::Duration::ZERO).unwrap();
    assert_eq!(ps.get(), 2);
}

/// F3: the end-of-run leak check lists (and removes) this harness's own durable emulators,
/// not only `sam-rs-<pid>-*` containers. The planted container is only created, never
/// started, from a local image.
#[test]
fn end_of_run_leak_check_includes_own_emulators() {
    const IMAGE: &str = "public.ecr.aws/sam/build-python3.12:latest-x86_64";
    let ready = std::process::Command::new("docker")
        .args(["image", "inspect", IMAGE])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !ready {
        let strict = std::env::var("SAM_RS_STRICT").as_deref() == Ok("1");
        assert!(!strict, "Docker with {IMAGE} is required (SAM_RS_STRICT=1)");
        println!("SKIP: Docker or {IMAGE} unavailable");
        return;
    }
    let me = std::process::id();
    let run = harness::proc_start_time(me).expect("own start time");
    let name = harness::emulator_name(me, &run, 0xf3f3);
    let ok = std::process::Command::new("docker")
        .args(["create", "--pull", "never", "--name", &name, IMAGE, "true"])
        .stdout(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    assert!(ok, "docker create {name}");
    let leaked = harness::own_leaked_containers(std::time::SystemTime::now(), false);
    let left = std::process::Command::new("docker")
        .args(["ps", "-aq", "--filter", &format!("name=^/{name}$")])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default();
    let _ = std::process::Command::new("docker")
        .args(["rm", "-f", "-v", &name])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    let leaked = leaked.unwrap();
    assert!(leaked.iter().any(|l| l.starts_with(&name)), "{leaked:?}");
    assert!(left.is_empty(), "{name} not removed");
}

/// F4: with M2_JOBS > 1, a real-HOME or pull-backstop failure names every case whose window
/// overlapped the failing one; other failures, and serial runs, are left as they are.
#[test]
fn shared_guard_failures_name_the_overlapping_cases() {
    use harness::Outcome;
    use std::time::Duration;
    let s = Duration::from_secs;
    let ids: Vec<String> = ["a", "b", "c", "d"].map(String::from).to_vec();
    // a [0,10) overlaps b [5,15) and c [9,20); d [10,12) starts as a ends.
    let windows = [(s(0), s(10)), (s(5), s(15)), (s(9), s(20)), (s(10), s(12))];
    assert_eq!(harness::overlapping(&windows, 0), [1, 2]);
    assert_eq!(harness::overlapping(&windows, 3), [1, 2]);
    let home = "a: the run wrote outside its sandbox (the real HOME must stay untouched): x";
    let pull = "d: registry access in a test (tests never pull or reach a registry): docker events: the daemon pulled img during the case";
    let fresh = || {
        vec![
            Outcome::Fail(vec![home.into()]),
            Outcome::Fail(vec!["stdout differs".into()]),
            Outcome::Pass,
            Outcome::Fail(vec![pull.into()]),
        ]
    };
    let mut serial = fresh();
    harness::note_overlaps(&ids, &mut serial, &windows, 1);
    assert!(matches!(&serial[0], Outcome::Fail(d) if d.len() == 1));
    let mut par = fresh();
    harness::note_overlaps(&ids, &mut par, &windows, 8);
    let lines = |o: &Outcome| match o {
        Outcome::Fail(d) => d.clone(),
        _ => Vec::new(),
    };
    let a = lines(&par[0]);
    assert_eq!(a.len(), 2, "{a:?}");
    assert!(
        a[1].contains("2 other case(s) ran during this one: b, c"),
        "{a:?}"
    );
    assert!(a[1].contains("re-run with M2_JOBS=1"), "{a:?}");
    assert_eq!(lines(&par[1]), ["stdout differs"]);
    assert!(
        lines(&par[3])[1].contains(": b, c;"),
        "{:?}",
        lines(&par[3])
    );
}

/// F7: the interrupter's join is timed as its own phase (`signal`), not as daemon work.
#[test]
fn interrupt_join_is_timed_as_its_own_phase() {
    let (_d, case, bin) = script_case(
        "exec sleep 5",
        serde_json::json!({"args": [], "interrupt_after_ms": 200, "interrupt_kill_after_ms": 300}),
    );
    harness::take_phases();
    harness::run_case(&case, &harness::Side::Rust { bin }).unwrap();
    let phases = harness::take_phases();
    assert!(phases.contains_key(harness::PHASE_SIGNAL), "{phases:?}");
    assert!(phases.contains_key(harness::PHASE_RS), "{phases:?}");
}

/// F8: a skipped case reads `skipped` in the verdict list, not UNEXPECTED (the run's exit code
/// ignores skips).
#[test]
fn skipped_case_verdict_reads_skipped() {
    use harness::Outcome;
    let case = |spec: serde_json::Value| harness::Case {
        id: "build/v".into(),
        command: "build".into(),
        dir: PathBuf::from("/nonexistent"),
        spec,
    };
    let plain = case(serde_json::json!({}));
    let gap = case(serde_json::json!({"gap": "refused mode"}));
    let v = |c: &harness::Case, o: Outcome| harness::verdict(c, &o);
    assert_eq!(
        v(&plain, Outcome::Skip("no Docker".into())),
        "build/v\tSKIP\tskipped"
    );
    assert_eq!(v(&plain, Outcome::Pass), "build/v\tPASS\texpected");
    assert_eq!(
        v(&plain, Outcome::Fail(vec!["x".into()])),
        "build/v\tFAIL\tUNEXPECTED"
    );
    assert_eq!(
        v(&gap, Outcome::Fail(vec!["x".into()])),
        "build/v\tFAIL\texpected"
    );
}

/// F9: a panic in a case's harness code becomes that case's failure at once, and no marker
/// accepts it, so the run's exit code is 1 even for a case expected to fail.
#[test]
fn harness_panic_fails_the_case_and_the_run() {
    use harness::Outcome;
    let gap = harness::Case {
        id: "build/p".into(),
        command: "build".into(),
        dir: PathBuf::from("/nonexistent"),
        spec: serde_json::json!({"gap": "refused mode"}),
    };
    let o = harness::caught(&gap.id, || panic!("expected.json parses: boom"));
    let Outcome::Fail(d) = &o else {
        panic!("{o:?}")
    };
    assert_eq!(d[0], "harness panic: expected.json parses: boom");
    assert!(harness::as_expected(&gap, &o).is_err());
    assert_eq!(harness::verdict(&gap, &o), "build/p\tFAIL\tUNEXPECTED");
    let ok = harness::caught(&gap.id, || Outcome::Pass);
    assert!(matches!(ok, Outcome::Pass));
}

/// Runs `case` on a thread; `None` when it has not returned within `secs` (the run would
/// have wedged on it).
fn run_within(
    case: harness::Case,
    bin: PathBuf,
    secs: u64,
) -> Option<Result<serde_json::Value, String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(harness::run_case(&case, &harness::Side::Rust { bin }));
    });
    rx.recv_timeout(std::time::Duration::from_secs(secs)).ok()
}

/// fin2 wedge: a command that ignores the harness's SIGINT and outlives every kill delay
/// is killed at the case's `timeout_s` and fails that case; the run goes on.
#[test]
fn child_ignoring_sigint_fails_its_case_instead_of_wedging() {
    let (_d, case, bin) = script_case(
        "trap '' INT\nexec sleep 600",
        serde_json::json!({
            "args": [],
            "interrupt_after_ms": 1000,
            "interrupt_kill_after_ms": 600_000,
            "timeout_s": 3
        }),
    );
    let r = run_within(case, bin, 60).expect("run_case returned within 60 s");
    let e = r.unwrap_err();
    assert!(
        e.contains("local-invoke/lane-probe: the command: still running after 3 s, killed"),
        "{e}"
    );
}

/// fin2 wedge: a server case whose request fails (here: the listener closes after the
/// readiness probe, so the request's connect is refused) still gets its signal and, as it
/// ignores SIGINT, its SIGKILL 30 s later; the case fails with the request's error.
#[test]
fn server_request_error_still_stops_the_server() {
    let pids = tempfile::tempdir().unwrap();
    let pid_file = pids.path().join("grandchild");
    let (_d, case, bin) = script_case(
        &format!(
            "sleep 600 >/dev/null 2>&1 &\necho $! >{}\n{}",
            pid_file.display(),
            r#"trap '' INT
exec python3 -c 'import socket, sys, time
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", int(sys.argv[1])))
s.listen()
s.accept()
s.close()
time.sleep(600)' "$2""#
        ),
        serde_json::json!({
            "args": ["--port", "<PORT>"],
            "server": {"requests": [{"method": "GET", "path": "/"}]}
        }),
    );
    let r = run_within(case, bin, 90).expect("run_case returned within 90 s");
    let grandchild = Reap::read(&pid_file);
    let e = r.unwrap_err();
    assert!(e.contains("connect:"), "{e}");
    // r16 re-review R2: the SIGKILL went to the server's process group.
    assert!(
        grandchild.gone(),
        "the server's child {} outlived its SIGKILL",
        grandchild.0
    );
}

/// Kills the pid on drop (a test that fails leaves no `sleep 600` behind).
struct Reap(u32);

impl Reap {
    fn read(path: &std::path::Path) -> Reap {
        Reap(
            std::fs::read_to_string(path)
                .unwrap()
                .trim()
                .parse()
                .unwrap(),
        )
    }

    /// Gone (or a zombie) within 5 s.
    fn gone(&self) -> bool {
        for _ in 0..250 {
            match std::fs::read_to_string(format!("/proc/{}/stat", self.0)) {
                Err(_) => return true,
                Ok(st)
                    if st
                        .rsplit(')')
                        .next()
                        .unwrap_or("")
                        .trim_start()
                        .starts_with('Z') =>
                {
                    return true
                }
                Ok(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
        false
    }
}

impl Drop for Reap {
    fn drop(&mut self) {
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &self.0.to_string()])
            .stderr(std::process::Stdio::null())
            .status();
    }
}

/// r16 re-review R2: a case's command that outlives its `timeout_s` is killed with its whole
/// process group, so what it started (npm, pip, the docker CLI) does not keep running.
#[test]
fn case_timeout_kills_the_commands_children_too() {
    let pids = tempfile::tempdir().unwrap();
    let pid_file = pids.path().join("grandchild");
    let (_d, case, bin) = script_case(
        &format!(
            "sleep 600 >/dev/null 2>&1 &\necho $! >{}\nexec sleep 600",
            pid_file.display()
        ),
        serde_json::json!({"args": [], "timeout_s": 3}),
    );
    let r = run_within(case, bin, 60).expect("run_case returned within 60 s");
    let grandchild = Reap::read(&pid_file);
    let e = r.unwrap_err();
    assert!(
        e.contains("local-invoke/lane-probe: the command: still running after 3 s, killed"),
        "{e}"
    );
    assert!(
        grandchild.gone(),
        "the command's child {} outlived the timeout",
        grandchild.0
    );
}

/// r16 re-review R1: dropping a fake's accept loop returns even when the wake connect fails
/// (at the fd limit, `socket()` gives EMFILE) and the accept stays blocked. Here the wake
/// goes to a closed port, so the connect is refused and nothing wakes the accept.
#[test]
fn accept_loop_drop_returns_when_the_wake_connect_fails() {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let closed = std::net::TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap();
    let mut accept = harness::fake_aws::serve_until_dropped(listener, |_| {}).unwrap();
    std::sync::Arc::get_mut(&mut accept)
        .expect("the only handle")
        .set_wake_addr(closed);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        drop(accept);
        let _ = tx.send(());
    });
    rx.recv_timeout(std::time::Duration::from_secs(30))
        .expect("AcceptLoop::drop returned within 30 s");
}
