//! No debug or trace log of a cloud command prints credentials: every M2 case that signs
//! with the dummy `m2` profile (`--profile m2`, secret `m2-profile-secret`) is re-run on
//! the sam-rs side with `--debug` and `SAM_LOG=trace`, and neither stdout nor stderr may
//! carry the profile's secret key (review-r7-cli-cloud §4; the redaction is `log_redact`).

#[path = "m2/harness.rs"]
mod harness;

const SECRET: &str = "m2-profile-secret";

#[test]
fn debug_and_trace_logs_never_print_the_profile_secret() {
    let bin = std::path::PathBuf::from(env!("CARGO_BIN_EXE_sam"));
    let side = harness::Side::Rust { bin };
    let mut ran = 0;
    let mut leaks = Vec::new();
    for mut case in harness::cases()
        .into_iter()
        .filter(|c| !c.container() && c.args().windows(2).any(|w| w == ["--profile", "m2"]))
    {
        let mut args = case.spec["args"].as_array().cloned().unwrap_or_default();
        args.push("--debug".into());
        case.spec["args"] = args.into();
        case.spec["env"]["SAM_LOG"] = "trace".into();
        case.spec["ignore_stderr"] = false.into();
        let out = harness::run_case(&case, &side).unwrap_or_else(|e| panic!("{}: {e}", case.id));
        let text = format!("{}{}", out["stdout"], out["stderr"]);
        assert!(
            out["stderr"].as_str().is_some_and(|s| !s.is_empty()),
            "{}: --debug printed nothing on stderr",
            case.id
        );
        if text.contains(SECRET) {
            leaks.push(case.id.clone());
        }
        ran += 1;
    }
    assert!(ran >= 18, "only {ran} --profile m2 cases");
    assert!(leaks.is_empty(), "secret in debug output: {leaks:?}");
    println!("redaction checked on {ran} cases");
}
