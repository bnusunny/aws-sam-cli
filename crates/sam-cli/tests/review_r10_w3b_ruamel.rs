//! Reviewer corpus for r10/w3b (independent of tests/w3b-ruamel): see
//! tests/review-w3b-ruamel/gen.py (inputs) and rec.py (upstream samcli 1.174.1 + ruamel.yaml
//! 0.19.1 under `unshare -rn`). No Python runs here.
//!
//! Each (input, variant) goes through `modifiers::apply` on a real file, as `sam init` does,
//! and must leave Python's bytes and LOG.warning lines, or fail with Python's exception class
//! and leave the file Python leaves.
//! Exception messages are reported (REVIEW_W3B_REPORT) but only the class gates: an upstream
//! modifier exception is a traceback, a pinned divergence in M2.

use std::path::Path;
use std::time::{Duration, Instant};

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

fn latin1(s: &str) -> Vec<u8> {
    s.chars()
        .map(|c| u8::try_from(u32::from(c)).unwrap())
        .collect()
}

/// Mismatches found by this review (analysis/review-r10-w3b.md), listed so the test guards
/// every other input; each entry goes once its finding is fixed.
const KNOWN: &[(&str, &str)] = &[
    (
        "p_plane16.yaml",
        "F7: documented shortcut, U+10F800.. stands in for surrogates",
    ),
    (
        "p_plane16_plain.yaml",
        "F7: documented shortcut, U+10F800.. stands in for surrogates",
    ),
];

#[test]
fn review_w3b_corpus_matches_ruamel() {
    let here = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/review-w3b-ruamel");
    let expected = std::fs::read_to_string(here.join("expected.jsonl")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("template.yaml");
    let (mut total, mut bad, mut msgs, mut slow) = (0, Vec::new(), Vec::new(), Vec::new());
    for line in expected.lines() {
        let rec: Value = serde_json::from_str(line).unwrap();
        let name = rec["name"].as_str().unwrap();
        let raw = std::fs::read(here.join("inputs").join(name)).unwrap();
        for (key, mods) in VARIANTS {
            total += 1;
            let py = &rec[key];
            std::fs::write(&file, &raw).unwrap();
            let t = Instant::now();
            let res = std::panic::catch_unwind(|| {
                for m in mods {
                    modifiers::apply(&file, *m)?;
                }
                Ok::<(), (&str, String)>(())
            });
            if t.elapsed() > Duration::from_secs(2) {
                slow.push(format!("{name} [{key}] {:?}", t.elapsed()));
            }
            let Ok(res) = res else {
                bad.push(format!("PANIC {name} [{key}]"));
                continue;
            };
            let want_exc = py["exc"].as_str();
            let mut why = Vec::new();
            match (&res, want_exc) {
                (Ok(()), None) => {
                    let got = std::fs::read(&file).unwrap();
                    let want = latin1(py["out"].as_str().unwrap());
                    if got != want {
                        why.push(format!(
                            "out:\n  py: {:?}\n  rs: {:?}",
                            String::from_utf8_lossy(&want),
                            String::from_utf8_lossy(&got)
                        ));
                    }
                }
                (Err((class, msg)), Some(w)) => {
                    let wclass = w.split(':').next().unwrap();
                    if *class != wclass {
                        why.push(format!("exc class:\n  py: {w}\n  rs: {class}: {msg}"));
                    } else if msg != w {
                        msgs.push(format!("MSG {name} [{key}]\n  py: {w}\n  rs: {msg}"));
                    }
                    // the file a failed init leaves (a modifier may have written first)
                    let got = std::fs::read(&file).unwrap();
                    let want = latin1(py["file"].as_str().unwrap());
                    if got != want {
                        why.push(format!(
                            "file after the error:\n  py: {:?}\n  rs: {:?}",
                            String::from_utf8_lossy(&want),
                            String::from_utf8_lossy(&got)
                        ));
                    }
                }
                (Ok(()), Some(w)) => why.push(format!("py fails, rs succeeds:\n  py: {w}")),
                (Err((class, msg)), None) => {
                    why.push(format!("rs fails, py succeeds:\n  rs: {class}: {msg}"))
                }
            }
            // `apply` prints the sanity warning to stderr; replay the chain on the text to
            // compare the warning lines too.
            if res.is_ok() && want_exc.is_none() {
                let mut text = String::from_utf8_lossy(&raw)
                    .replace("\r\n", "\n")
                    .replace('\r', "\n");
                let mut warn = Vec::<String>::new();
                for m in mods {
                    let r = modifiers::modify_named(&text, *m, "<PATH>").unwrap();
                    warn.extend(r.warning.map(str::to_owned));
                    text = r.text;
                }
                let want: Vec<String> = py["warn"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|s| s.as_str().unwrap().to_owned())
                    .collect();
                if warn != want {
                    why.push(format!("warn: py={want:?} rs={warn:?}"));
                }
            }
            let known = KNOWN.iter().any(|(k, _)| *k == name);
            if !why.is_empty() && !known {
                bad.push(format!("DIFF {name} [{key}]\n{}", why.join("\n")));
            }
        }
    }
    let report = format!(
        "review w3b corpus: {} of {total} match\n{}\n\nslow:\n{}\n\nmessage-only differences ({}):\n{}",
        total - bad.len(),
        bad.join("\n"),
        slow.join("\n"),
        msgs.len(),
        msgs.join("\n")
    );
    if let Ok(p) = std::env::var("REVIEW_W3B_REPORT") {
        std::fs::write(p, &report).unwrap();
    }
    assert!(bad.is_empty() && slow.is_empty(), "{report}");
}
