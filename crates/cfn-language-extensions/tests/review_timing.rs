//! Reviewer: resolution time per nesting depth. Nested `Fn::Base64` (output grows 4/3x
//! per level) and `Fn::ToJsonString` (escaping roughly doubles the text per level) take
//! exponential time and memory in depth, as their output does in upstream Python; every
//! other shape is linear. `cargo test --profile bench --test review_timing -- --ignored --nocapture`.
use cfn_language_extensions::{process_template, ResolutionMode};
use serde_json::{json, Value};
use std::time::Instant;

type Shape = (&'static str, Box<dyn Fn(Value) -> Value>, Value);

fn nest(d: usize, f: &dyn Fn(Value) -> Value, leaf: Value) -> Value {
    (0..d).fold(leaf, |v, _| f(v))
}

#[test]
#[ignore]
fn timing() {
    let shapes: Vec<Shape> = vec![
        ("base64", Box::new(|v| json!({"Fn::Base64": v})), json!("x")),
        (
            "select",
            Box::new(|v| json!({"Fn::Select": [0, [v]]})),
            json!("x"),
        ),
        ("length", Box::new(|v| json!({"Fn::Length": v})), json!([1])),
        (
            "tojson",
            Box::new(|v| json!({"Fn::ToJsonString": {"k": v}})),
            json!(1),
        ),
        (
            "join",
            Box::new(|v| json!({"Fn::Join": ["", [v]]})),
            json!("x"),
        ),
        (
            "sub",
            Box::new(|v| json!({"Fn::Sub": ["${A}", {"A": v}]})),
            json!("x"),
        ),
        (
            "if",
            Box::new(|v| json!({"Fn::If": ["C", v, 1]})),
            json!("x"),
        ),
        ("list", Box::new(|v| json!([v])), json!("x")),
        ("map", Box::new(|v| json!({"k": v})), json!("x")),
    ];
    for (name, f, leaf) in &shapes {
        for d in [8usize, 16, 24, 32, 40] {
            let t = json!({"Transform": "AWS::LanguageExtensions",
                "Conditions": {"C": {"Fn::Equals": [1, 1]}},
                "Resources": {"T": {"Type": "AWS::SNS::Topic", "Properties": {"V": nest(d, f, leaf.clone())}}}});
            let t = t.as_object().unwrap().clone();
            let s = Instant::now();
            let r = process_template(&t, None, None, ResolutionMode::Partial);
            let ms = s.elapsed().as_secs_f64() * 1e3;
            eprintln!(
                "{name} d={d}: {ms:.1} ms {}",
                if r.is_ok() { "ok" } else { "err" }
            );
            if ms > 3000.0 {
                break;
            }
        }
    }
}
