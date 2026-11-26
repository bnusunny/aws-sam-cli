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
