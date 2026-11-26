//! Reviewer's differential cases (tests/review/gen_review_cases.py, Python results in
//! tests/golden/review.jsonl from tests/review/review_oracle.py). Every case must give
//! byte-identical output or identical "<Class>: <message>", and must not panic.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;

use serde_json::{Map, Value};

use cfn_language_extensions::{
    expand_language_extensions, process_template, DynamicArtifactProperty, Error,
    PseudoParameterValues, ResolutionMode,
};
use sam_template::pyjson::{dumps, DumpOptions};

fn crate_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn py_dumps(v: &Value) -> String {
    let opts = DumpOptions {
        ensure_ascii: false,
        ..Default::default()
    };
    dumps(v, &opts)
}

fn pseudo_of(v: &Value) -> Option<PseudoParameterValues> {
    let o = v.as_object()?;
    let s = |k: &str| o.get(k).and_then(Value::as_str).map(str::to_string);
    Some(PseudoParameterValues {
        region: s("region").unwrap_or_default(),
        account_id: s("account_id").unwrap_or_default(),
        stack_id: s("stack_id"),
        stack_name: s("stack_name"),
        notification_arns: None,
        partition: s("partition"),
        url_suffix: s("url_suffix"),
    })
}

fn dyn_value(p: &DynamicArtifactProperty) -> Value {
    let strs = |v: &[String]| Value::Array(v.iter().map(|s| Value::String(s.clone())).collect());
    let mut m = Map::new();
    m.insert("foreach_key".into(), p.foreach_key.clone().into());
    m.insert("loop_name".into(), p.loop_name.clone().into());
    m.insert("loop_variable".into(), p.loop_variable.clone().into());
    m.insert("collection".into(), strs(&p.collection));
    m.insert("resource_key".into(), p.resource_key.clone().into());
    m.insert("resource_type".into(), p.resource_type.clone().into());
    m.insert("property_name".into(), p.property_name.clone().into());
    m.insert("property_value".into(), p.property_value.clone());
    m.insert(
        "collection_is_parameter_ref".into(),
        p.collection_is_parameter_ref.into(),
    );
    m.insert(
        "collection_parameter_name".into(),
        p.collection_parameter_name
            .clone()
            .map_or(Value::Null, Value::String),
    );
    m.insert(
        "outer_loops".into(),
        Value::Array(
            p.outer_loops
                .iter()
                .map(|(k, v, c)| Value::Array(vec![k.clone().into(), v.clone().into(), strs(c)]))
                .collect(),
        ),
    );
    Value::Object(m)
}

/// `Ok(output text)` or `Err("<Class>: <message>")`, as the oracle records them.
fn run(case: &Value, template: Map<String, Value>) -> Result<String, String> {
    let params = case["parameters"].as_object().cloned();
    let describe = |e: Error, expand: bool| {
        let class = if expand && e.is_invalid_template() {
            "InvalidSamDocumentException"
        } else {
            e.class_name()
        };
        format!("{class}: {e}")
    };
    if case["api"] == "expand" {
        let r = expand_language_extensions(&template, params.as_ref(), true)
            .map_err(|e| describe(e, true))?;
        let mut m = Map::new();
        m.insert(
            "had_language_extensions".into(),
            r.had_language_extensions.into(),
        );
        m.insert(
            "expanded_template".into(),
            Value::Object(r.expanded_template),
        );
        m.insert(
            "dynamic_artifact_properties".into(),
            Value::Array(
                r.dynamic_artifact_properties
                    .iter()
                    .map(dyn_value)
                    .collect(),
            ),
        );
        return Ok(py_dumps(&Value::Object(m)));
    }
    let mode = if case["mode"] == "full" {
        ResolutionMode::Full
    } else {
        ResolutionMode::Partial
    };
    let out = process_template(&template, params.as_ref(), pseudo_of(&case["pseudo"]), mode)
        .map_err(|e| describe(e, false))?;
    Ok(py_dumps(&Value::Object(out)))
}

#[test]
fn review_cases_match_python() {
    let golden = std::fs::read_to_string(crate_dir().join("tests/golden/review.jsonl")).unwrap();
    let (mut n, mut same, mut errs) = (0, 0, 0);
    let mut failures = Vec::new();
    for line in golden.lines() {
        let case: Value = serde_json::from_str(line).unwrap();
        let id = case["id"].as_str().unwrap().to_string();
        let text = std::fs::read_to_string(
            crate_dir()
                .join("tests/fixtures/review")
                .join(case["source"].as_str().unwrap()),
        )
        .unwrap();
        let spec: Value = serde_json::from_str(&text).unwrap();
        let template = spec["template"].as_object().cloned().unwrap();
        let expected: Result<String, String> = if case["ok"] == true {
            Ok(case["output"].as_str().unwrap().to_string())
        } else {
            Err(case["error"].as_str().unwrap().to_string())
        };
        n += 1;
        match catch_unwind(AssertUnwindSafe(|| run(&case, template))) {
            Err(_) => failures.push(format!("{id}: PANIC")),
            Ok(got) if got == expected => {
                same += 1;
                errs += usize::from(got.is_err());
            }
            Ok(got) => failures.push(format!(
                "{id}\n  python: {}\n  rust:   {}",
                cut(&format!("{expected:?}")),
                cut(&format!("{got:?}"))
            )),
        }
    }
    eprintln!("review: {same}/{n} identical ({errs} identical errors)");
    assert_eq!(n, 917, "review cases run (a truncated golden must fail)");
    assert!(
        failures.is_empty(),
        "{} differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

fn cut(s: &str) -> String {
    if s.chars().count() > 700 {
        format!("{}...", s.chars().take(700).collect::<String>())
    } else {
        s.to_string()
    }
}
