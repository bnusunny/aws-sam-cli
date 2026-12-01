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
