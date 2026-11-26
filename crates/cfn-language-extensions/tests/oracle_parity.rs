//! Differential parity with aws-sam-cli 1.174.1's own `samcli.lib.cfn_language_extensions`.
//!
//! `tests/golden/langext.jsonl` was written by `tests/oracle/langext_oracle.py` (upstream's
//! Python over three corpora: upstream's compatibility templates, the integration-test
//! templates, and `tests/fixtures/fuzz/` from `tests/oracle/gen_fuzz.py`). For every case
//! this test runs the same API on the same input and requires byte-identical output: the
//! expanded template as `json.dumps(..., ensure_ascii=False)` text (key order included), or
//! the same `<ExceptionClass>: <message>`. A case where both sides fail only counts when
//! upstream's classification says it is meant to fail (`expect == "error"`); an
//! unclassified compat template (`expect == "unknown"`) must still match exactly.
//!
//! The compat and integration corpora are read from the upstream checkout
//! (`SAM_UPSTREAM_DIR` or an ancestor `upstream/`); without one they print SKIP, and fail
//! under `SAM_RS_STRICT=1`. The fuzz corpus needs nothing outside the crate.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use cfn_language_extensions::{
    expand_language_extensions, process_template, DynamicArtifactProperty, Error,
    PseudoParameterValues, ResolutionMode,
};
use sam_template::pyjson::{dumps, DumpOptions};

fn crate_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn upstream_dir() -> Option<PathBuf> {
    let probe = Path::new("aws-sam-cli/tests/unit/lib/cfn_language_extensions");
    if let Ok(d) = std::env::var("SAM_UPSTREAM_DIR") {
        return Some(PathBuf::from(d)).filter(|p| p.join(probe).is_dir());
    }
    crate_dir()
        .ancestors()
        .map(|a| a.join("upstream"))
        .find(|p| p.join(probe).is_dir())
}

fn skip(why: &str) {
    if std::env::var_os("SAM_RS_STRICT").is_some_and(|v| v == "1") {
        panic!("SAM_RS_STRICT=1 and {why}");
    }
    eprintln!("SKIP: {why}");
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

fn load(case: &Value, upstream: Option<&Path>) -> Option<Map<String, Value>> {
    let source = case["source"].as_str().unwrap();
    match case["corpus"].as_str().unwrap() {
        "fuzz" => {
            let text = std::fs::read_to_string(crate_dir().join(source)).unwrap();
            let spec: Value = serde_json::from_str(&text).unwrap();
            spec["template"].as_object().cloned()
        }
        "compat" => {
            let mut text = std::fs::read_to_string(upstream?.join(source)).unwrap();
            if case["placeholder"] == true {
                text = text.replace("$RESOURCE_ATTRIBUTE", "DeletionPolicy");
            }
            serde_json::from_str::<Value>(&text)
                .unwrap()
                .as_object()
                .cloned()
        }
        _ => {
            let text = std::fs::read_to_string(upstream?.join(source)).unwrap();
            sam_template::yaml::load_template(&text, sam_template::LoadMode::Cli)
                .unwrap()
                .as_object()
                .cloned()
        }
    }
}

#[test]
fn parity_with_upstream_python() {
    let golden = std::fs::read_to_string(crate_dir().join("tests/golden/langext.jsonl")).unwrap();
    let upstream = upstream_dir();
    if upstream.is_none() {
        skip("no upstream checkout: the compat and integ corpora are not checked");
    }
    let mut stats: std::collections::BTreeMap<String, [usize; 4]> = Default::default();
    let mut failures = Vec::new();
    for line in golden.lines() {
        let case: Value = serde_json::from_str(line).unwrap();
        let corpus = case["corpus"].as_str().unwrap().to_string();
        let Some(template) = load(&case, upstream.as_deref()) else {
            continue;
        };
        let expected: Result<String, String> = if case["ok"] == true {
            Ok(case["output"].as_str().unwrap().to_string())
        } else {
            Err(case["error"].as_str().unwrap().to_string())
        };
        let got = run(&case, template);
        let s = stats.entry(corpus).or_default();
        s[0] += 1;
        if got == expected {
            s[1] += 1;
            if expected.is_err() {
                s[2] += 1;
                if case["expect"] == "error" {
                    s[3] += 1;
                }
            }
        } else {
            failures.push(format!(
                "{}\n  python: {}\n  rust:   {}",
                case["id"].as_str().unwrap(),
                truncate(&format!("{expected:?}")),
                truncate(&format!("{got:?}"))
            ));
        }
    }
    for (corpus, [n, same, errs, meant]) in &stats {
        eprintln!("{corpus}: {same}/{n} identical ({errs} identical errors, {meant} of them meant to fail)");
    }
    // A truncated golden must fail: every corpus has its full count (compat and integ
    // need the upstream checkout, which strict mode requires).
    let count = |c: &str| stats.get(c).map_or(0, |s| s[0]);
    assert_eq!(count("fuzz"), 600, "fuzz cases run");
    if upstream.is_some() {
        assert_eq!(count("compat"), 252, "compat cases run");
        assert_eq!(count("integ"), 14, "integ cases run");
    }
    assert!(
        failures.is_empty(),
        "{} differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
    // Every identical error must be a case upstream classifies as failing, or an
    // unclassified compat template (still byte-identical).
    for line in golden.lines() {
        let case: Value = serde_json::from_str(line).unwrap();
        if case["ok"] == false {
            assert!(
                case["expect"] == "error" || case["expect"] == "unknown",
                "{} fails but is meant to succeed",
                case["id"]
            );
        } else {
            assert!(
                case["expect"] != "error",
                "{} succeeds but is meant to fail",
                case["id"]
            );
        }
    }
}

fn truncate(s: &str) -> String {
    if s.chars().count() > 600 {
        format!("{}...", s.chars().take(600).collect::<String>())
    } else {
        s.to_string()
    }
}
