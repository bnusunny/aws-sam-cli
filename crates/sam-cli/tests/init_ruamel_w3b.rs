//! W3b differential corpus: the ruamel.yaml round-trip constructs `sam init --tracing /
//! --application-insights / --structured-logging` meets in a template (directives and
//! document markers, anchors/aliases and merge keys, non-string keys, `!!` / verbatim / named
//! / %-escaped tags, int / float / timestamp forms, a comment after a block scalar indicator).
//!
//! Inputs: tests/w3b-ruamel/inputs (make_inputs.py). Expected: tests/w3b-ruamel/recorded.jsonl,
//! recorded from samcli 1.174.1 + ruamel.yaml 0.19.1 by record.py under `unshare -rn`. No
//! Python runs here. Every (input, variant) must give Python's bytes, its LOG.warning lines,
//! or its exception class, and leave the file Python leaves (also after an error).

use std::path::Path;

use sam_cli::commands::init::modifiers::{self, Modifier};
use serde_json::Value;

const VARIANTS: [(&str, &[Modifier]); 4] = [
    ("tracing", &[Modifier::Tracing]),
    ("application_insights", &[Modifier::ApplicationInsights]),
    ("structured_logging", &[Modifier::StructuredLogging]),
    (
        "all",
        &[
            Modifier::Tracing,
            Modifier::ApplicationInsights,
            Modifier::StructuredLogging,
        ],
    ),
];

struct Got {
    ok: Option<String>,
    exc: Option<String>,
    warn: Vec<String>,
    pywarn: Vec<String>,
}

fn run(text: &str, mods: &[Modifier]) -> Got {
    let mut text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut warn = Vec::new();
    let pywarn = Vec::new();
    for m in mods {
        match modifiers::modify_named(&text, *m, "<PATH>") {
            Ok(r) => {
                warn.extend(r.warning.map(str::to_owned));
                text = r.text;
            }
            Err(e) => {
                return Got {
                    ok: None,
                    exc: Some(format!("{}: {e}", e.class())),
                    warn,
                    pywarn,
                };
            }
        }
    }
    Got {
        ok: Some(text),
        exc: None,
        warn,
        pywarn,
    }
}

fn latin1(s: &str) -> Vec<u8> {
    s.chars()
        .map(|c| u8::try_from(u32::from(c)).unwrap())
        .collect()
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn w3b_constructs_match_ruamel() {
    let here = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/w3b-ruamel");
    let recorded = std::fs::read_to_string(here.join("recorded.jsonl")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("template.yaml");
    let mut total = 0;
    let mut bad = Vec::new();
    for line in recorded.lines() {
        let rec: Value = serde_json::from_str(line).unwrap();
        let name = rec["name"].as_str().unwrap();
        let input = std::fs::read_to_string(here.join("inputs").join(name)).unwrap();
        for (key, mods) in VARIANTS {
            total += 1;
            let py = &rec[key];
            let want_out = py["out"].as_str().map(str::to_owned);
            let want_exc = py["exc"].as_str().map(str::to_owned);
            let got = std::panic::catch_unwind(|| run(&input, mods));
            let Ok(got) = got else {
                bad.push(format!("PANIC {name} [{key}]"));
                continue;
            };
            let mut why = Vec::new();
            if got.ok != want_out {
                why.push(format!(
                    "out:\n  py: {want_out:?}\n  rs: {:?}",
                    got.ok.as_deref()
                ));
            }
            // A modifier exception is a traceback upstream (pinned divergence in M2): the
            // exception class is the contract, not its message.
            let class = |e: &Option<String>| {
                e.as_deref()
                    .map(|e| e.split(':').next().unwrap_or("").to_owned())
            };
            if class(&got.exc) != class(&want_exc) {
                why.push(format!("exc:\n  py: {want_exc:?}\n  rs: {:?}", got.exc));
            }
            if got.warn != strs(&py["warn"]) {
                why.push(format!("warn: py={:?} rs={:?}", py["warn"], got.warn));
            }
            // Python `warnings` occur only on inputs that then fail (ReusedAnchorWarning
            // before the duplicate-anchor error); sam-rs does not print them.
            if got.ok.is_some() && got.pywarn != strs(&py["pywarn"]) {
                why.push(format!("pywarn: py={:?} rs={:?}", py["pywarn"], got.pywarn));
            }
            // the file `sam init` leaves, through the same file path, also on an error (a
            // modifier may have written before it failed)
            let raw = std::fs::read(here.join("inputs").join(name)).unwrap();
            std::fs::write(&file, &raw).unwrap();
            for m in mods {
                if modifiers::apply(&file, *m).is_err() {
                    break;
                }
            }
            let left = std::fs::read(&file).unwrap();
            let want = latin1(py["file"].as_str().unwrap());
            if left != want {
                why.push(format!(
                    "file:\n  py: {:?}\n  rs: {:?}",
                    String::from_utf8_lossy(&want),
                    String::from_utf8_lossy(&left)
                ));
            }
            if !why.is_empty() {
                bad.push(format!("DIFF {name} [{key}]\n{}", why.join("\n")));
            }
        }
    }
    let report = format!(
        "w3b corpus: {} of {total} match\n{}",
        total - bad.len(),
        bad.join("\n")
    );
    if let Ok(p) = std::env::var("W3B_REPORT") {
        std::fs::write(p, &report).unwrap();
    }
    assert!(bad.is_empty(), "{report}");
}
