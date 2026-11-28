//! M2 per-command checks in `cargo test`: every non-Docker case in `tests/m2/cases` must
//! match its recorded Python sam 1.174.1 output (`--help` cases included), except cases
//! marked `gap` (a refused mode) or `divergence`, which must still differ. `make m2` runs the same cases (plus the
//! Docker ones) and prints the strict and core-path readings.

#[path = "m2/harness.rs"]
mod harness;

use harness::Outcome;

#[test]
fn m2_cases_match_python_sam() {
    let bin = std::path::PathBuf::from(env!("CARGO_BIN_EXE_sam"));
    let strict = std::env::var("SAM_RS_STRICT").as_deref() == Ok("1");
    let mut failures = Vec::new();
    let mut ran = 0;
    for case in harness::cases().into_iter().filter(|c| !c.container()) {
        match harness::check(&case, &bin, false) {
            Outcome::Skip(why) if strict => {
                failures.push(format!("{}: SAM_RS_STRICT=1 and {why}", case.id))
            }
            Outcome::Skip(why) => println!("SKIP {}: {why}", case.id),
            // Unmarked and help cases must pass; gap / divergence cases must still differ.
            outcome => match harness::as_expected(&case, &outcome) {
                Ok(()) => ran += 1,
                Err(e) => failures.push(e),
            },
        }
    }
    assert!(
        failures.is_empty(),
        "M2 cases failed:\n{}",
        failures.join("\n")
    );
    assert!(ran > 0, "no M2 case ran");
    println!("M2 cases passed: {ran}");
}

/// Review r8 M7: a Docker case may not name a real registry (the host daemon, outside the
/// netns, would push towards it), and must not pull.
#[test]
fn docker_case_guards() {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    std::fs::create_dir_all(dir.path().join("input")).unwrap();
    let bin = std::path::PathBuf::from(env!("CARGO_BIN_EXE_sam"));
    let mk = |args: serde_json::Value| harness::Case {
        id: "package/guard".into(),
        command: "package".into(),
        dir: dir.path().to_owned(),
        spec: serde_json::json!({"docker": true, "args": args}),
    };
    let side = harness::Side::Rust { bin };
    let e = harness::run_case(
        &mk(serde_json::json!([
            "package",
            "--image-repository",
            "123456789012.dkr.ecr.us-east-1.amazonaws.com/repo"
        ])),
        &side,
    )
    .unwrap_err();
    assert!(e.contains("names a real registry"), "{e}");
    let e =
        harness::run_case(&mk(serde_json::json!(["build", "--use-container"])), &side).unwrap_err();
    assert!(e.contains("--skip-pull-image"), "{e}");
    std::fs::write(
        dir.path().join("input/samconfig.toml"),
        "image_repositories = [\"F=1.dkr.ecr.us-east-1.amazonaws.com/r\"]\n",
    )
    .unwrap();
    let e = harness::run_case(&mk(serde_json::json!(["package"])), &side).unwrap_err();
    assert!(e.contains("input"), "{e}");
}
