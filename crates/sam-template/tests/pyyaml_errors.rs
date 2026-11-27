//! `sam_template::pyyaml::check` against PyYAML 6.0.3: `data/pyyaml_errors.json` holds
//! `str(exc)` (or null when it parses) of `yaml.compose(text, Loader=SafeLoader)` for
//! hand-written and mutated translator-template snippets (`data/pyyaml_errors_gen.py`).

use sam_template::pyyaml;

#[test]
fn errors_match_pyyaml() {
    let cases: Vec<serde_json::Value> =
        serde_json::from_str(include_str!("data/pyyaml_errors.json")).unwrap();
    let mut failures = Vec::new();
    for c in &cases {
        let text = c["yaml"].as_str().unwrap();
        let want = c["pyyaml"].as_str();
        let got = pyyaml::check(text).err();
        if got.as_deref() != want {
            failures.push(format!("{text:?}\n  rust:   {got:?}\n  pyyaml: {want:?}"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} differ:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
}
