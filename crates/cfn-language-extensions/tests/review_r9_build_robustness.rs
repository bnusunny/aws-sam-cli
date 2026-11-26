//! Review r9/langext-build: `build::template_for_output` must not panic on malformed
//! `Fn::ForEach` shapes and must not overflow the stack on deep nesting.

use std::collections::BTreeSet;

use cfn_language_extensions::build::{template_for_output, BuildOutputs};
use serde_json::{json, Map, Value};

fn run(original: Value, modified: Value, built: &[&str]) -> Map<String, Value> {
    let a: BTreeSet<String> = built.iter().map(|s| s.to_string()).collect();
    let s = BTreeSet::new();
    let o = BuildOutputs {
        artifacts: &a,
        stack_outputs: &s,
        stack_path: "",
    };
    template_for_output(
        original.as_object().unwrap(),
        modified.as_object().unwrap(),
        &Map::new(),
        &o,
    )
    .expect("no error for malformed shapes: left as written, like upstream")
}

#[test]
fn malformed_foreach_shapes_are_left_alone() {
    let fn_body = json!({"${N}F": {"Type": "AWS::Serverless::Function",
        "Properties": {"CodeUri": "src/${N}"}}});
    let shapes = [
        json!("not a list"),
        json!({}),
        json!([]),
        json!(["N"]),
        json!(["N", ["A"]]),
        json!([1, ["A"], fn_body.clone()]),
        json!(["N", ["A"], "body"]),
        json!(["N", ["A"], null]),
        json!(["N", "A,B", fn_body.clone()]),
        json!(["N", {"Ref": "Missing"}, fn_body.clone()]),
        json!(["N", {"Fn::Split": [",", 3]}, fn_body.clone()]),
        json!(["N", [1, null, {"x": 1}, ["y"]], fn_body.clone()]),
        json!(["N", [], fn_body.clone()]),
        json!(["N", ["A"], {"${N}F": "scalar"}]),
        json!(["N", ["A"], {"${N}F": {"Type": 5, "Properties": []}}]),
        json!(["N", ["A"], {"${N}F": {"Type": "AWS::Serverless::Function",
            "Properties": {"CodeUri": null, "Layers": "x"}}}]),
        json!(["N", ["A"], {"Fn::ForEach::Inner": "bad"}]),
        json!(["N", ["A"], {"Fn::ForEach::Inner": ["M", ["x"], {"${N}${M}": 1}]}]),
    ];
    for shape in shapes {
        let original = json!({"Resources": {"Fn::ForEach::L": shape.clone(), "Plain": 3}});
        // A modified template with odd shapes too.
        let modified = json!({"Resources": {"AF": "x", "Plain": {"Properties": 1}}});
        let _ = run(original, modified, &["AF", "Plain"]);
    }
    // Non-object Resources / Mappings.
    let _ = run(json!({"Resources": []}), json!({"Resources": "x"}), &[]);
    let _ = run(
        json!({"Mappings": "x", "Resources": {"Fn::ForEach::L": ["N", ["A"], fn_body]}}),
        json!({"Resources": {"AF": {"Properties": {"CodeUri": "AF"}}}}),
        &["AF"],
    );
}

/// 160 nested `Fn::ForEach` levels (one value each), near what the YAML loader admits
/// (`sam-template` MAX_DEPTH 512, about 3 levels per ForEach), on the test thread's 2 MiB
/// stack. Debug builds overflow at about 350 levels; the loader cap keeps that unreachable.
#[test]
fn deep_nesting_does_not_overflow() {
    let depth = 160;
    let mut key = String::from("F");
    for i in 0..depth {
        key.push_str(&format!("${{V{i}}}"));
    }
    let mut body = json!({ key.clone(): {"Type": "AWS::Serverless::Function",
        "Properties": {"CodeUri": format!("src/${{V{}}}", depth - 1)}}});
    for i in (0..depth).rev() {
        body = json!({ format!("Fn::ForEach::L{i}"): [format!("V{i}"), ["x"], body] });
    }
    let expanded = format!("F{}", "x".repeat(depth));
    let original = json!({ "Resources": body });
    let modified = json!({"Resources": { expanded.clone(): {"Properties": {"CodeUri": "built"}}}});
    let out = run(original, modified, &[&expanded]);
    assert!(out["Mappings"].as_object().is_some_and(|m| m.len() == 1));
}
