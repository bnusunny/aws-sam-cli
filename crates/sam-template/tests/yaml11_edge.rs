//! YAML 1.1 edge cases against recorded PyYAML output.
//!
//! `data/pyyaml_edge_cases.json` was produced by PyYAML 6.0.3 `safe_load` with upstream's
//! CloudFormation tag constructor and `json.dumps(v, default=str)` (so timestamps render
//! as Python `str()`, which is `LoadMode::Translator`). `"ERROR"` means PyYAML raised.
//! Cases JSON cannot represent (`.inf`, integers over 64 bits) are left out on purpose.

use sam_template::pyjson::{self, DumpOptions};
use sam_template::yaml::{self, LoadMode};

#[test]
fn edge_cases_match_pyyaml() {
    let cases: Vec<serde_json::Value> =
        serde_json::from_str(include_str!("data/pyyaml_edge_cases.json")).unwrap();
    let mut failures = Vec::new();
    for c in &cases {
        let text = c["yaml"].as_str().unwrap();
        let want = c["pyyaml"].as_str().unwrap();
        let got = match yaml::load(text, LoadMode::Translator) {
            Ok(v) => pyjson::dumps(&v, &DumpOptions::default()),
            Err(_) => "ERROR".to_owned(),
        };
        if got != want {
            failures.push(format!("{text:?}\n  rust:   {got}\n  pyyaml: {want}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
