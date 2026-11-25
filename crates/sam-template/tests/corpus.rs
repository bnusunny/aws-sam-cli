//! Template IO over upstream's translator corpus (`tests/translator/input/*.yaml`).
//!
//! * `round_trip_all_inputs`: load -> YAML emit -> load, and load -> JSON -> load, give the
//!   same value (key order included) for every input.
//! * `matches_pyyaml`: the loaded value, written with `pyjson::dumps`, is byte-identical
//!   to `json.dumps(yaml_parse(text))` from PyYAML with upstream's tag constructor. Runs
//!   when `python3` with PyYAML is installed; otherwise it says so and passes.
//!
//! The corpus is read in place from an upstream checkout: `SAM_UPSTREAM_DIR` (the
//! directory holding `serverless-application-model`), else the first ancestor of this
//! crate with `upstream/serverless-application-model`. Without one the tests skip.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use sam_template::pyjson::{self, DumpOptions};
use sam_template::yaml::{self, LoadMode};

fn input_dir() -> Option<PathBuf> {
    let rel = Path::new("serverless-application-model/tests/translator/input");
    if let Ok(d) = std::env::var("SAM_UPSTREAM_DIR") {
        return Some(Path::new(&d).join(rel)).filter(|p| p.is_dir());
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .map(|a| a.join("upstream").join(rel))
        .find(|p| p.is_dir())
}

fn inputs() -> Option<Vec<(String, String)>> {
    let dir = input_dir()?;
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "yaml"))
        .collect();
    files.sort();
    Some(
        files
            .into_iter()
            .map(|p| {
                let name = p.file_name().unwrap().to_string_lossy().into_owned();
                (name, std::fs::read_to_string(&p).unwrap())
            })
            .collect(),
    )
}

#[test]
fn round_trip_all_inputs() {
    let Some(cases) = inputs() else {
        skip("upstream translator inputs not found (set SAM_UPSTREAM_DIR)");
        return;
    };
    let mut failures = Vec::new();
    for (name, text) in &cases {
        let result = (|| -> Result<(), String> {
            let v1 = yaml::load(text, LoadMode::Translator).map_err(|e| e.to_string())?;
            let emitted = yaml::to_yaml_string(&v1);
            let v2 = yaml::load(&emitted, LoadMode::Translator)
                .map_err(|e| format!("re-load of emitted YAML: {e}\n{emitted}"))?;
            let j1 = serde_json::to_string(&v1).unwrap();
            if j1 != serde_json::to_string(&v2).unwrap() {
                return Err(format!("YAML round trip changed the value:\n{emitted}"));
            }
            let v3: serde_json::Value = serde_json::from_str(&j1).unwrap();
            if j1 != serde_json::to_string(&v3).unwrap() {
                return Err("JSON round trip changed the value".into());
            }
            Ok(())
        })();
        if let Err(e) = result {
            failures.push(format!("{name}: {e}"));
        }
    }
    println!(
        "ROUNDTRIP {} / {}",
        cases.len() - failures.len(),
        cases.len()
    );
    if std::env::var("SAM_CORPUS_ANY").is_err() {
        assert_eq!(cases.len(), 905, "upstream corpus size changed");
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

const PYYAML_ORACLE: &str = r#"
import sys, json, yaml
from yaml import ScalarNode, SequenceNode
def ctor(loader, prefix, node):
    tag = node.tag[1:]
    key = tag if tag in ("Ref", "Condition") else "Fn::" + tag
    if tag == "GetAtt" and isinstance(node.value, str):
        v = node.value.split(".", 1)
    elif isinstance(node, ScalarNode):
        v = loader.construct_scalar(node)
    elif isinstance(node, SequenceNode):
        v = loader.construct_sequence(node)
    else:
        v = loader.construct_mapping(node)
    return {key: v}
yaml.SafeLoader.add_multi_constructor("!", ctor)
for path in sys.stdin.read().splitlines():
    with open(path, encoding="utf-8") as f:
        try:
            out = json.dumps(yaml.safe_load(f))
        except Exception as e:
            out = "ERROR " + type(e).__name__
    print(out)
"#;

#[test]
fn matches_pyyaml() {
    let Some(dir) = input_dir() else {
        skip("upstream translator inputs not found (set SAM_UPSTREAM_DIR)");
        return;
    };
    let cases = inputs().unwrap();
    let child = Command::new("python3")
        .args(["-I", "-c", PYYAML_ORACLE])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let Ok(mut child) = child else {
        skip("python3 not available");
        return;
    };
    let paths: String = cases
        .iter()
        .map(|(n, _)| format!("{}\n", dir.join(n).display()))
        .collect();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(paths.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    if !out.status.success() {
        skip(&format!(
            "PyYAML oracle failed (PyYAML installed?): {}",
            String::from_utf8_lossy(&out.stderr)
        ));
        return;
    }
    let lines: Vec<&str> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
    assert_eq!(lines.len(), cases.len());
    let mut failures = Vec::new();
    for ((name, text), want) in cases.iter().zip(lines) {
        let got = match yaml::load(text, LoadMode::Translator) {
            Ok(v) => pyjson::dumps(&v, &DumpOptions::default()),
            Err(e) => format!("ERROR {e}"),
        };
        let both_error = got.starts_with("ERROR") && want.starts_with("ERROR");
        if got != want && !both_error {
            failures.push(format!("{name}:\n  rust:   {got}\n  pyyaml: {want}"));
        }
    }
    println!(
        "PYYAML-PARITY {} / {}",
        cases.len() - failures.len(),
        cases.len()
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A test's fixture or tool is missing: print SKIP for a dev run, fail the test when
/// `SAM_RS_STRICT=1` (`make check-strict`), so a missing tool cannot hide a regression.
fn skip(why: &str) {
    if std::env::var_os("SAM_RS_STRICT").is_some_and(|v| v == "1") {
        panic!("SAM_RS_STRICT=1 and {why}");
    }
    eprintln!("SKIP: {why}");
}
