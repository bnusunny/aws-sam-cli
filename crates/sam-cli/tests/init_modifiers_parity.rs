//! `sam init --tracing / --application-insights / --structured-logging` parity over the
//! aws-sam-cli-app-templates corpus.
//!
//! `tests/m2/ruamel_modifiers_oracle.py` renders every app template's `template.yaml` and
//! runs samcli 1.174.1's modifiers (ruamel.yaml round trip) on it, one at a time and all
//! three in order. The corpus is deduplicated by input text (208 distinct templates). For
//! every (input, variant) pair the output and the sanity-check warnings must be equal to
//! [`modifiers::modify`]'s; where Python raised, the Rust side must raise too, with the
//! same `<Exception class>: <message>` text.
//!
//! Needs `python3` with ruamel.yaml, jinja2 and PyYAML, and the upstream checkouts
//! (`aws-sam-cli`, `aws-sam-cli-app-templates`) under `SAM_UPSTREAM_DIR` or an `upstream/`
//! directory above the crate. Missing pieces skip on a dev run and fail under
//! `SAM_RS_STRICT=1`. The oracle always runs in a network namespace (`unshare -rn`,
//! `python3 -I`) with dummy AWS credentials set inside the script; when `unshare` is not
//! available the test fails instead of running it without one.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use sam_cli::commands::init::modifiers::{self, Modifier};
use serde_json::Value;

/// A test's fixture or tool is missing: print SKIP for a dev run, fail the test when
/// `SAM_RS_STRICT=1` (`make check-strict`), so a missing tool cannot hide a regression.
fn skip(why: &str) {
    if std::env::var_os("SAM_RS_STRICT").is_some_and(|v| v == "1") {
        panic!("SAM_RS_STRICT=1 and {why}");
    }
    eprintln!("SKIP: {why}");
}

fn upstream_dir() -> Option<PathBuf> {
    let ok =
        |p: &Path| p.join("aws-sam-cli").is_dir() && p.join("aws-sam-cli-app-templates").is_dir();
    if let Ok(d) = std::env::var("SAM_UPSTREAM_DIR") {
        return Some(PathBuf::from(d)).filter(|p| ok(p));
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .map(|a| a.join("upstream"))
        .find(|p| ok(p))
}

/// The oracle's scratch dir; its `template.yaml` is the file name Python's errors print.
fn scratch() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("ruamel-oracle")
}

fn run_oracle(upstream: &Path) -> Result<String, String> {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/m2/ruamel_modifiers_oracle.py");
    let scratch = scratch();
    // Never without the network namespace: no fallback to a plain `python3`.
    let out = Command::new("unshare")
        .args(["-rn", "python3", "-I"])
        .arg(&script)
        .arg(upstream)
        .arg(&scratch)
        .output()
        .unwrap_or_else(|e| panic!("unshare -rn python3 could not start ({e}); the oracle never runs outside a network namespace"));
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        if err.contains("unshare") {
            panic!("unshare -rn failed ({err}); the oracle never runs outside a network namespace");
        }
        return Err(format!(
            "oracle failed (python3 with ruamel.yaml + jinja2 + PyYAML needed): {err}"
        ));
    }
    String::from_utf8(out.stdout).map_err(|e| e.to_string())
}

/// `{"out", "err", "warn"}` of the Rust modifiers, as the oracle prints it.
fn apply_all(input: &str, mods: &[Modifier]) -> Value {
    let mut text = input.to_owned();
    let mut warn = Vec::new();
    let name = scratch().join("template.yaml").display().to_string();
    for m in mods {
        match modifiers::modify_named(&text, *m, &name) {
            Ok(r) => {
                text = r.text;
                warn.extend(r.warning);
            }
            Err(e) => return serde_json::json!({"out": null, "err": e.to_string(), "warn": warn}),
        }
    }
    serde_json::json!({"out": text, "err": null, "warn": warn})
}

#[test]
fn modifiers_match_ruamel_over_app_templates() {
    let Some(upstream) = upstream_dir() else {
        skip("upstream aws-sam-cli / aws-sam-cli-app-templates not found (set SAM_UPSTREAM_DIR)");
        return;
    };
    let jsonl = match run_oracle(&upstream) {
        Ok(s) => s,
        Err(e) => {
            skip(&e);
            return;
        }
    };
    let cases = [
        ("tracing", vec![Modifier::Tracing]),
        ("application_insights", vec![Modifier::ApplicationInsights]),
        ("structured_logging", vec![Modifier::StructuredLogging]),
        (
            "all",
            vec![
                Modifier::Tracing,
                Modifier::ApplicationInsights,
                Modifier::StructuredLogging,
            ],
        ),
    ];
    let (mut files, mut total, mut both_err, mut failures) = (0, 0, 0, Vec::new());
    let mut seen = BTreeSet::new();
    for line in jsonl.lines() {
        let rec: Value = serde_json::from_str(line).expect("oracle JSON");
        files += 1;
        let input = rec["input"].as_str().unwrap_or_default();
        // The corpus repeats templates (same text under several runtimes): count each once.
        if !seen.insert(input.to_owned()) {
            continue;
        }
        let name = rec["name"].as_str().unwrap_or_default();
        for (key, mods) in &cases {
            total += 1;
            let want = &rec[*key];
            let got = apply_all(input, mods);
            if !want["err"].is_null() && !got["err"].is_null() {
                both_err += 1;
            }
            if got != *want {
                failures.push(format!("{name} [{key}]: want {want}\n    got {got}"));
            }
        }
    }
    assert_eq!(files, 258, "app-templates corpus size changed");
    assert_eq!(seen.len(), 208, "distinct app-template inputs changed");
    eprintln!("{total} (input, variant) pairs over {} distinct inputs; {both_err} raise on both sides with equal text", seen.len());
    assert!(
        failures.is_empty(),
        "{}/{total} ruamel results differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
