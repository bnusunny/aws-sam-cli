//! Review r9/langext-build F1: an accepted `divergence` case is accepted only for the sam-rs
//! result its `sam_rs_expect` pins. A changed sam-rs result, or a missing pin, must fail.

#[path = "m2/harness.rs"]
mod harness;

use harness::Case;

fn no_flag_case() -> Case {
    harness::cases()
        .into_iter()
        .find(|c| c.id == "build/langext-upstream-without-flag")
        .expect("the no-flag Language Extensions divergence case exists")
}

fn verdict(case: &Case) -> Result<(), String> {
    let bin = std::path::PathBuf::from(env!("CARGO_BIN_EXE_sam"));
    harness::as_expected(case, &harness::check(case, &bin, false))
}

#[test]
fn no_flag_divergence_is_pinned_to_sam_rs_output() {
    let case = no_flag_case();
    let pin = &case.spec["sam_rs_expect"];
    assert_eq!(pin["exit_code"], 0, "sam-rs builds the regular functions");
    let files = &pin["files"];
    assert!(files[".aws-sam/build/AlphaFunction/main.py"].is_null());
    assert!(files[".aws-sam/build/template.yaml"]
        .as_str()
        .is_some_and(|t| t.contains("Fn::ForEach::Functions")));
    verdict(&case).expect("the pinned sam-rs result is accepted");
}

#[test]
fn divergence_with_a_different_sam_rs_result_fails() {
    let mut case = no_flag_case();
    case.spec["sam_rs_expect"]["exit_code"] = 101.into();
    let e = verdict(&case).unwrap_err();
    assert!(e.contains("sam_rs_expect: exit_code: want 101"), "{e}");

    let mut case = no_flag_case();
    case.spec["sam_rs_expect"]["files"][".aws-sam/build/AlphaFunction/main.py"] = "x".into();
    assert!(verdict(&case).is_err());
}

#[test]
fn divergence_without_a_pin_fails() {
    let mut case = no_flag_case();
    case.spec.as_object_mut().unwrap().remove("sam_rs_expect");
    let e = verdict(&case).unwrap_err();
    assert!(e.contains("sam_rs_expect: missing"), "{e}");
}
