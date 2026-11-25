//! M2 per-command checks in `cargo test`: every non-Docker case in `tests/m2/cases` must
//! match its recorded Python sam 1.174.1 output, except cases marked `gap` (a refused mode),
//! `help` or `divergence`, which must still differ. `make m2` runs the same cases (plus the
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
    for case in harness::cases().into_iter().filter(|c| !c.docker()) {
        match harness::check(&case, &bin, false) {
            Outcome::Skip(why) if strict => {
                failures.push(format!("{}: SAM_RS_STRICT=1 and {why}", case.id))
            }
            Outcome::Skip(why) => println!("SKIP {}: {why}", case.id),
            // Unmarked cases must pass; gap / help / divergence cases must still differ.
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
