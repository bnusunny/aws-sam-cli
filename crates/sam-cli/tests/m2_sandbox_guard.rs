//! The M2 harness refuses a run that writes outside its case sandbox: `init/loc-cc-file-traversal`
//! (a rendered file name of `../../esc.txt` inside project `proj`) is re-run with `-o` moved so
//! that the traversal climbs out of the sandbox, and the harness must report it. (A traversing
//! project name is refused by sam-rs itself since review-r10-w3 F1.)

#[path = "m2/harness.rs"]
mod harness;

fn traversal_case(output_dir: &str) -> harness::Case {
    let mut case = harness::cases()
        .into_iter()
        .find(|c| c.id == "init/loc-cc-file-traversal")
        .expect("the traversal case exists");
    case.spec["args"] =
        serde_json::json!(["init", "--location", "tmpl", "--no-input", "-o", output_dir]);
    case
}

fn run(case: &harness::Case) -> Result<serde_json::Value, String> {
    let bin = std::path::PathBuf::from(env!("CARGO_BIN_EXE_sam"));
    harness::run_case(case, &harness::Side::Rust { bin })
}

#[test]
fn traversal_inside_the_sandbox_is_accepted() {
    // case/out/proj/../../esc.txt: inside the case dir.
    run(&traversal_case("out")).expect("stays inside the sandbox");
}

#[test]
fn traversal_past_the_sandbox_root_is_refused() {
    // case/../proj/../../esc.txt is case/../../esc.txt: beside the sandbox root.
    let e = run(&traversal_case("..")).unwrap_err();
    assert!(e.contains("esc.txt appeared outside the sandbox"), "{e}");
}

#[test]
fn outside_sandbox_paths_are_checked() {
    // case/proj/../../esc.txt is the sandbox root's `esc.txt`: named as a forbidden target.
    let mut case = traversal_case(".");
    case.spec["outside_sandbox"] = serde_json::json!(["../esc.txt"]);
    let e = run(&case).unwrap_err();
    assert!(e.contains("esc.txt appeared outside the sandbox"), "{e}");
}
