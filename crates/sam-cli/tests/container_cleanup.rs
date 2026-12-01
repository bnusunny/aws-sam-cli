//! Review r8 H3: `sam build --use-container` removes its build container and the
//! `--mount-with WRITE` `tmp-<uuid>` dir on success, on a failed build, on SIGINT and on
//! SIGTERM. Driven by the M2 harness (`check_leftovers`, `signal`) on the sam-rs binary;
//! the SIGINT, failure and success cases are also compared with Python sam by `make m2`.
//! SIGTERM is sam-rs only: Python dies on it without cleaning up.
//!
//! Needs Docker and the local `public.ecr.aws/sam/build-python3.12:latest-x86_64` image
//! (the cases use `--skip-pull-image`); without them it is skipped, and fails under
//! `SAM_RS_STRICT=1` / `CI`.

#[path = "m2/harness.rs"]
mod harness;

use serde_json::json;

const IMAGE: &str = "public.ecr.aws/sam/build-python3.12:latest-x86_64";

fn ready() -> bool {
    let ok = std::process::Command::new("docker")
        .args(["image", "inspect", IMAGE])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    let ci = ["SAM_RS_STRICT", "CI", "SAM_RS_REQUIRE_DOCKER"]
        .iter()
        .any(|k| std::env::var(k).is_ok_and(|v| !v.is_empty() && v != "0" && v != "false"));
    if !ok {
        assert!(!ci, "Docker with {IMAGE} is required (strict/CI mode)");
        println!("SKIP: Docker or {IMAGE} unavailable");
    }
    ok
}

fn case(id: &str) -> harness::Case {
    harness::cases()
        .into_iter()
        .find(|c| c.id == id)
        .unwrap_or_else(|| panic!("no case {id}"))
}

fn run(c: &harness::Case) -> serde_json::Value {
    let bin = std::path::PathBuf::from(env!("CARGO_BIN_EXE_sam"));
    harness::run_case(c, &harness::Side::Rust { bin }).unwrap_or_else(|e| panic!("{}: {e}", c.id))
}

#[test]
fn use_container_leaves_no_container_or_tmp_dir() {
    if !ready() {
        return;
    }
    let none = json!({"containers": 0, "tmp_dirs": 0});
    for (id, code) in [
        ("build/use-container-mount-write", 0),
        ("build/use-container-error-cleanup", 1),
        ("build/use-container-sigint", 1),
    ] {
        let r = run(&case(id));
        assert_eq!(r["exit_code"], code, "{id}: {r}");
        assert_eq!(r["leftovers"], none, "{id}: {r}");
        if id.ends_with("sigint") {
            let err = r["stderr"].as_str().unwrap_or("");
            assert!(err.ends_with("\nAborted!\n"), "SIGINT: {r}");
        }
    }
    let mut term = case("build/use-container-sigint");
    term.spec["signal"]["sig"] = json!("TERM");
    let r = run(&term);
    assert_eq!(r["exit_code"], 143, "SIGTERM: {r}");
    assert_eq!(r["leftovers"], none, "SIGTERM: {r}");
}

/// A pid that has exited (and been reaped) in this test.
fn dead_pid() -> u32 {
    let mut c = std::process::Command::new("true")
        .spawn()
        .expect("spawn true");
    let pid = c.id();
    c.wait().expect("wait true");
    pid
}

/// Review r10/w2 F3: emulator names carry their harness's pid and run id, and only a name of
/// that exact form whose owner is gone counts as leaked.
#[test]
fn emulator_owner_and_liveness() {
    let me = std::process::id();
    let run = harness::proc_start_time(me).expect("own start time");
    let name = harness::emulator_name(me, &run, 0xabc);
    assert_eq!(name, format!("sam-m2-emu-{me}-{run}-0000000000000abc"));
    assert_eq!(harness::emulator_owner(&name), Some((me, run.clone())));
    assert!(harness::owner_alive(me, &run));
    // Same pid, other start time: a reused pid is not the owner.
    assert!(!harness::owner_alive(me, &format!("{run}1")));
    assert!(!harness::owner_alive(dead_pid(), &run));
    for other in [
        "sam-m2-emu-123-c87e72fd2445c9b4", // older form: no run id, never touched
        "sam-m2-emu-123-456-c87e72fd2445c9b",
        "sam-m2-emu-123-456-c87e72fd2445c9b4-x",
        "sam-m2-emu-12a-456-c87e72fd2445c9b4",
        "x-sam-m2-emu-123-456-c87e72fd2445c9b4",
        "sam-durable-execution-emulator",
    ] {
        assert_eq!(harness::emulator_owner(other), None, "{other}");
    }
}

/// The ports the harness hands to a program that binds them later (`<PORT>`, `<DEBUG_PORT>`,
/// the emulator port) come from below the kernel's ephemeral range, where Docker and every
/// `bind(0)` cannot take them first, and are bindable on 127.0.0.1.
#[test]
fn harness_ports_avoid_the_ephemeral_range() {
    let low = harness::ephemeral_low();
    let mut seen = std::collections::HashSet::new();
    for _ in 0..50 {
        let p = harness::free_port().expect("free port");
        if low > 10_100 {
            assert!((10_000..low).contains(&p), "{p} not below {low}");
        }
        // Bounded wait: a child another test thread forks while the probe socket is open holds
        // a copy of it until its exec, so the port can read busy for a moment after the probe.
        let free = (0..100).any(|_| {
            let ok = std::net::TcpListener::bind(("127.0.0.1", p)).is_ok();
            if !ok {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            ok
        });
        assert!(free, "port {p} stayed busy for 1 s");
        seen.insert(p);
    }
    assert!(seen.len() > 1, "always the same port: {seen:?}");
}

/// r16: with cases running side by side (`M2_JOBS`), a port is handed out once per harness
/// process, so two cases never get the same `<PORT>` before either binds it. 1200 picks from
/// 8 threads over the ~22k ports below the ephemeral range would repeat one almost surely
/// without the record (birthday bound).
#[test]
fn harness_ports_are_handed_out_once_across_threads() {
    let picks: Vec<u16> = std::thread::scope(|s| {
        let threads: Vec<_> = (0..8)
            .map(|_| {
                s.spawn(|| {
                    (0..150)
                        .map(|_| harness::free_port().expect("free port"))
                        .collect::<Vec<u16>>()
                })
            })
            .collect();
        threads
            .into_iter()
            .flat_map(|t| t.join().expect("thread"))
            .collect()
    });
    let unique: std::collections::HashSet<u16> = picks.iter().copied().collect();
    assert_eq!(unique.len(), picks.len(), "a port was handed out twice");
}

/// The sweep's test fixtures are invisible to the production sweep: a planted name under
/// [`harness::EMU_TEST_PREFIX`] is neither matched by the production `name=` filter nor owned
/// under the production prefix, so no concurrent production sweep can remove it (the race
/// that made `sweep_removes_only_dead_owners_emulators` fail about half the time).
#[test]
fn test_emulators_are_outside_the_production_sweep() {
    let me = std::process::id();
    let run = harness::proc_start_time(me).expect("own start time");
    let planted = harness::emulator_name_in(harness::EMU_TEST_PREFIX, dead_pid(), &run, 1);
    assert!(!planted.contains("sam-m2-emu-"), "{planted}");
    assert_eq!(harness::emulator_owner(&planted), None);
    let owner = harness::emulator_owner_in(harness::EMU_TEST_PREFIX, &planted);
    assert!(owner.is_some_and(|(_, r)| r == run));
    let prod = harness::emulator_name(me, &run, 1);
    assert_eq!(
        harness::emulator_owner_in(harness::EMU_TEST_PREFIX, &prod),
        None
    );
}

/// r16 fix pass: two test processes' sweep fixtures never match each other's prefix, either
/// as the `docker ps --filter name=` substring or as an owner parse (the sweep test failed
/// when another worktree's gate ran it at the same time and swept its planted emulator).
#[test]
fn sweep_test_prefixes_are_per_process() {
    let me = std::process::id();
    let run = harness::proc_start_time(me).expect("own start time");
    let (a, b) = (
        harness::emu_test_prefix(),
        harness::emu_test_prefix_for(me + 1),
    );
    let theirs = harness::emulator_name_in(&b, dead_pid(), &run, 1);
    assert!(!theirs.contains(a.as_str()), "{a} matches {theirs}");
    assert_eq!(harness::emulator_owner_in(&a, &theirs), None);
    let mine = harness::emulator_name_in(&a, dead_pid(), &run, 1);
    assert!(harness::emulator_owner_in(&a, &mine).is_some());
    // Still outside the production sweep.
    assert!(!mine.contains("sam-m2-emu-"), "{mine}");
    // A pid that is a suffix of another's (1234 in 11234) does not match either.
    let (p1, p11) = (
        harness::emu_test_prefix_for(1234),
        harness::emu_test_prefix_for(11234),
    );
    let n11 = harness::emulator_name_in(&p11, 5, &run, 1);
    assert!(!n11.contains(p1.as_str()));
}

/// Review r10/w2 F3: the start-of-run sweep removes an emulator whose harness died (SIGKILL
/// skips `Drop`) and leaves a live harness's emulator and unlabelled names alone. The
/// containers are only created (never started: no port, no network), from a local image.
#[test]
fn sweep_removes_only_dead_owners_emulators() {
    if !ready() {
        return;
    }
    let me = std::process::id();
    let run = harness::proc_start_time(me).expect("own start time");
    let tag = u64::from(me) << 16;
    // Under the test prefix: a production sweep running concurrently (another test of this
    // binary reaching `CaseEmulator::for_case`, or another harness) must not see these.
    // r16 fix pass: and per process, so the same test in another process (another gate on
    // the shared daemon) never sweeps this one's planted "dead" emulator.
    let p = &harness::emu_test_prefix();
    let dead = harness::emulator_name_in(p, dead_pid(), &run, tag | 1);
    let live = harness::emulator_name_in(p, me, &run, tag | 2);
    let unlabelled = format!("{p}{me}-{:016x}", tag | 3);
    let exists = |n: &str| {
        std::process::Command::new("docker")
            .args(["container", "inspect", n])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    for n in [&dead, &live, &unlabelled] {
        let ok = std::process::Command::new("docker")
            .args(["create", "--pull", "never", "--name", n, IMAGE, "true"])
            .stdout(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "docker create {n}");
    }
    let removed = harness::sweep_dead_emulators_in(p);
    let (gone, kept) = (!exists(&dead), [exists(&live), exists(&unlabelled)]);
    for n in [&dead, &live, &unlabelled] {
        let _ = std::process::Command::new("docker")
            .args(["rm", "-f", "-v", n])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    assert!(removed.contains(&dead), "{removed:?}");
    assert!(
        !removed.contains(&live) && !removed.contains(&unlabelled),
        "{removed:?}"
    );
    assert!(gone, "dead owner's emulator left");
    assert_eq!(kept, [true, true], "live / unlabelled emulator removed");
}
