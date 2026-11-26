//! `sam init --tracing / --application-insights / --structured-logging` parity over the
//! aws-sam-cli-app-templates corpus.
//!
//! `tests/m2/ruamel_modifiers_oracle.py` renders every app template's `template.yaml` and
//! runs samcli 1.174.1's modifiers (ruamel.yaml round trip) on it, one at a time and all
//! three in order; every output must be byte-equal to [`modifiers::modify`]'s, and where
//! Python raised (`null`) the Rust side must fail too.
//!
//! Needs `python3` with ruamel.yaml, jinja2 and PyYAML, and the upstream checkouts
//! (`aws-sam-cli`, `aws-sam-cli-app-templates`) under `SAM_UPSTREAM_DIR` or an `upstream/`
//! directory above the crate. Missing pieces skip on a dev run and fail under
//! `SAM_RS_STRICT=1`. The oracle runs in a network namespace when `unshare` allows it.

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

fn run_oracle(upstream: &Path) -> Result<String, String> {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/m2/ruamel_modifiers_oracle.py");
    let scratch = Path::new(env!("CARGO_TARGET_TMPDIR")).join("ruamel-oracle");
    let attempt = |offline: bool| {
        let mut c = if offline {
            let mut c = Command::new("unshare");
            c.args(["-rn", "python3"]);
            c
        } else {
            Command::new("python3")
        };
        c.arg(&script).arg(upstream).arg(&scratch).output()
    };
    let out = match attempt(true) {
        Ok(o) if o.status.success() => o,
        _ => attempt(false).map_err(|e| format!("python3 not available: {e}"))?,
    };
    if !out.status.success() {
        return Err(format!(
            "oracle failed (python3 with ruamel.yaml + jinja2 + PyYAML needed): {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    String::from_utf8(out.stdout).map_err(|e| e.to_string())
}

fn apply_all(input: &str, mods: &[Modifier]) -> Option<String> {
    let mut text = input.to_owned();
    for m in mods {
        text = modifiers::modify(&text, *m).ok()?.text;
    }
    Some(text)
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
    let (mut total, mut failures) = (0, Vec::new());
    for line in jsonl.lines() {
        let rec: Value = serde_json::from_str(line).expect("oracle JSON");
        let name = rec["name"].as_str().unwrap_or_default();
        let input = rec["input"].as_str().unwrap_or_default();
        for (key, mods) in &cases {
            total += 1;
            let want = rec[*key].as_str();
            let got = apply_all(input, mods);
            if got.as_deref() != want {
                failures.push(format!("{name} [{key}]"));
            }
        }
    }
    assert_eq!(total, 258 * 4, "app-templates corpus size changed");
    assert!(
        failures.is_empty(),
        "{}/{total} ruamel outputs differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
