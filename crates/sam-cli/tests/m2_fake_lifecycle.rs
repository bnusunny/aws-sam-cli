//! r16 fix pass (fin2 wedge): a finished case leaves no thread, socket or other fd behind.
//! A full `m2 check` runs 1388 cases in one process; each case's fakes used to leave their
//! accept thread parked and their listener open, 709 of each by the time a run wedged.
//!
//! The thread and fd counts are the whole process's, and this binary also holds the
//! harness's own unit tests, which run beside it. So the test re-runs itself alone in a
//! child process (`--exact`, one test thread) and measures there.

#[path = "m2/harness.rs"]
mod harness;

use std::os::unix::fs::PermissionsExt;

const CHILD: &str = "M2_LIFECYCLE_ALONE";

fn count(dir: &str) -> usize {
    std::fs::read_dir(dir).unwrap().count()
}

/// After a batch of cases with both fakes (`aws`, `durable`), the thread and fd counts are
/// back at what they were before the batch, and every fake's port is closed.
#[test]
fn cases_leave_no_threads_or_fds_behind() {
    if std::env::var_os(CHILD).is_none() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "cases_leave_no_threads_or_fds_behind",
                "--exact",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.status.success() && text.contains("1 passed"),
            "alone: {text}"
        );
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("input")).unwrap();
    let bin = dir.path().join("side.sh");
    // The side prints the fakes' endpoints, so the test can check they are closed after.
    std::fs::write(
        &bin,
        "#!/bin/sh\necho \"aws=$AWS_ENDPOINT_URL durable=$DURABLE_EXECUTIONS_EXTERNAL_EMULATOR_PORT\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let case = harness::Case {
        id: "local-execution-get/lifecycle-probe".into(),
        command: "local execution get".into(),
        dir: dir.path().to_owned(),
        spec: serde_json::json!({"args": [], "aws": true, "durable": {}}),
    };
    let side = harness::Side::Rust { bin };
    // One case first, so one-time state (lazy statics, the first fork's helpers) is in the
    // baseline.
    harness::run_case(&case, &side).expect("warm-up case");
    let (threads0, fds0) = (count("/proc/self/task"), count("/proc/self/fd"));
    let mut seen = Vec::new();
    for _ in 0..10 {
        let v = harness::run_case(&case, &side).expect("case");
        seen.push(v["stdout"].as_str().unwrap_or_default().to_owned());
    }
    // Threads end just after the join returns; poll briefly rather than race them.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let (mut threads, mut fds);
    loop {
        (threads, fds) = (count("/proc/self/task"), count("/proc/self/fd"));
        if (threads <= threads0 && fds <= fds0) || std::time::Instant::now() > deadline {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(
        threads <= threads0,
        "{threads} threads after 10 cases, {threads0} before"
    );
    assert!(fds <= fds0, "{fds} fds after 10 cases, {fds0} before");
    for out in &seen {
        let port = out
            .split_whitespace()
            .find_map(|w| w.strip_prefix("durable="))
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or_else(|| panic!("no durable port in {out:?}"));
        assert!(
            std::net::TcpStream::connect(("127.0.0.1", port)).is_err(),
            "durable fake on {port} still listening: {out}"
        );
    }
}
