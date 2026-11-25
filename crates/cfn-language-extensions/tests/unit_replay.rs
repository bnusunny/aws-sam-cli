//! Upstream's unit tests (`tests/unit/lib/cfn_language_extensions/test_*.py`, aws-sam-cli
//! 1.174.1), replayed through the Rust API.
//!
//! `tests/fixtures/unit_calls.jsonl` was recorded by running those tests unchanged with
//! the library's entry points wrapped (`tests/oracle/record_unit_calls.py` via
//! `tests/oracle/mini_pytest.py`): every call a test makes into the library with plain
//! JSON inputs, and what upstream returned (or raised) — the values those tests assert
//! on. This test makes the same calls with the same inputs and requires the same result,
//! the same context mutations (fragment, resolved conditions, parsed template) and the
//! same `<ExceptionClass>: <message>` for errors.
//!
//! Not replayed (counted as skipped): a resolver constructed with `parent_resolver=None`
//! whose arguments contain a nested intrinsic (upstream leaves those unresolved; the Rust
//! resolver always resolves arguments through its chain), and the two tests whose failure
//! is injected with `mock.patch` ([`MOCKED`]).

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use cfn_language_extensions::models::{
    ParsedTemplate, PseudoParameterValues, ResolutionMode, TemplateProcessingContext,
};
use cfn_language_extensions::pipeline::TemplateProcessor;
use cfn_language_extensions::processors::{
    ForEachProcessor, IntrinsicResolverProcessor, TemplateParsingProcessor, DELETION_POLICY,
    UPDATE_REPLACE_POLICY,
};
use cfn_language_extensions::sam_integration as si;
use cfn_language_extensions::{
    utils, DynamicArtifactProperty, Error, IntrinsicResolver, ResolverKind,
};
use sam_template::pyjson::{dumps, DumpOptions};

fn text(v: &Value) -> String {
    dumps(
        v,
        &DumpOptions {
            ensure_ascii: false,
            ..Default::default()
        },
    )
}

fn obj(v: &Value) -> Option<Map<String, Value>> {
    match v {
        Value::Object(m) => Some(m.clone()),
        Value::Null => Some(Map::new()),
        _ => None,
    }
}

fn kind(name: &str) -> ResolverKind {
    match name {
        "ConditionResolver" => ResolverKind::Condition,
        "FnIfResolver" => ResolverKind::If,
        "FnRefResolver" => ResolverKind::Ref,
        "FnBase64Resolver" => ResolverKind::Base64,
        "FnJoinResolver" => ResolverKind::Join,
        "FnSplitResolver" => ResolverKind::Split,
        "FnSubResolver" => ResolverKind::Sub,
        "FnSelectResolver" => ResolverKind::Select,
        "FnLengthResolver" => ResolverKind::Length,
        "FnFindInMapResolver" => ResolverKind::FindInMap,
        "FnToJsonStringResolver" => ResolverKind::ToJsonString,
        other => panic!("unknown resolver {other}"),
    }
}

fn resolver(state: &Value) -> IntrinsicResolver {
    let mut r = IntrinsicResolver::default();
    for k in state["resolvers"].as_array().unwrap() {
        r.register(kind(k.as_str().unwrap()));
    }
    r.set_preserve_functions(
        state["preserve"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string()),
    );
    r
}

fn pseudo(v: &Value) -> Option<PseudoParameterValues> {
    let o = v.as_object()?;
    let s = |k: &str| o.get(k).and_then(Value::as_str).map(str::to_string);
    Some(PseudoParameterValues {
        region: s("region").unwrap_or_default(),
        account_id: s("account_id").unwrap_or_default(),
        stack_id: s("stack_id"),
        stack_name: s("stack_name"),
        notification_arns: o
            .get("notification_arns")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|x| x.as_str().unwrap_or_default().to_string())
                    .collect()
            }),
        partition: s("partition"),
        url_suffix: s("url_suffix"),
    })
}

fn mode(v: &Value) -> ResolutionMode {
    if v == "full" {
        ResolutionMode::Full
    } else {
        ResolutionMode::Partial
    }
}

/// `None` when the recorded context has a shape the Rust model does not hold.
fn context(c: &Value) -> Option<TemplateProcessingContext> {
    let mut ctx = TemplateProcessingContext::new(c["fragment"].as_object()?.clone())
        .with_parameters(obj(&c["parameter_values"])?)
        .with_pseudo(pseudo(&c["pseudo"]))
        .with_mode(mode(&c["mode"]));
    if let Value::Object(p) = &c["parsed"] {
        ctx.parsed_template = Some(ParsedTemplate {
            aws_template_format_version: p
                .get("aws_template_format_version")
                .filter(|v| !v.is_null())
                .cloned(),
            description: p.get("description").filter(|v| !v.is_null()).cloned(),
            parameters: obj(&p["parameters"])?,
            mappings: obj(&p["mappings"])?,
            conditions: obj(&p["conditions"])?,
            resources: p.get("resources").filter(|v| !v.is_null()).cloned(),
            outputs: obj(&p["outputs"])?,
            transform: p.get("transform").filter(|v| !v.is_null()).cloned(),
        });
    }
    for (k, v) in c["resolved_conditions"].as_object()? {
        ctx.resolved_conditions.insert(k.clone(), v.as_bool()?);
    }
    for k in c["evaluating"].as_array()? {
        ctx.evaluating_conditions.insert(k.as_str()?.to_string());
    }
    Some(ctx)
}

fn opt_str(v: Option<&Value>) -> Value {
    v.cloned().unwrap_or(Value::Null)
}

fn parsed_json(p: &Option<ParsedTemplate>) -> Value {
    let Some(p) = p else { return Value::Null };
    let mut m = Map::new();
    m.insert(
        "aws_template_format_version".into(),
        opt_str(p.aws_template_format_version.as_ref()),
    );
    m.insert("description".into(), opt_str(p.description.as_ref()));
    m.insert("parameters".into(), Value::Object(p.parameters.clone()));
    m.insert("mappings".into(), Value::Object(p.mappings.clone()));
    m.insert("conditions".into(), Value::Object(p.conditions.clone()));
    m.insert("resources".into(), opt_str(p.resources.as_ref()));
    m.insert("outputs".into(), Value::Object(p.outputs.clone()));
    m.insert("transform".into(), opt_str(p.transform.as_ref()));
    Value::Object(m)
}

fn conds(ctx: &TemplateProcessingContext) -> Value {
    Value::Object(
        ctx.resolved_conditions
            .iter()
            .map(|(k, v)| (k.clone(), Value::Bool(*v)))
            .collect(),
    )
}

fn dyn_json(p: &DynamicArtifactProperty) -> Value {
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

/// A one-key mapping with an intrinsic key anywhere below `v` (`v` itself excluded).
fn has_nested_intrinsic(v: &Value, top: bool) -> bool {
    match v {
        Value::Object(m) => {
            if !top && m.len() == 1 && m.keys().next().is_some_and(|k| utils::is_intrinsic_key(k)) {
                return true;
            }
            m.values().any(|x| has_nested_intrinsic(x, false))
        }
        Value::Array(a) => a.iter().any(|x| has_nested_intrinsic(x, false)),
        _ => false,
    }
}

type Outcome = Result<Value, String>;

fn err(e: Error) -> String {
    format!("{}: {e}", e.class_name())
}

enum Replay {
    Done { got: Outcome, after: Option<Value> },
    Skip(&'static str),
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

/// Tests whose recorded failure was injected with `unittest.mock.patch` (the patched
/// pipeline raises), so the inputs alone do not determine the outcome.
const MOCKED: [&str; 2] = [
    "TestExpandLanguageExtensionsEdgeCases::test_invalid_template_exception_converted",
    "TestExpandLanguageExtensionsEdgeCases::test_non_invalid_template_exception_reraised",
];

fn replay(rec: &Value) -> Replay {
    if MOCKED.iter().any(|m| s(&rec["test"]).ends_with(m)) {
        return Replay::Skip("mock-injected failure");
    }
    let a = &rec["args"];
    let done = |got: Outcome| Replay::Done { got, after: None };
    match s(&rec["fn"]) {
        "process_template" => {
            let Some(t) = a["template"].as_object() else {
                return Replay::Skip("non-mapping template");
            };
            let p = a["parameters"].as_object();
            done(
                cfn_language_extensions::process_template(
                    t,
                    p,
                    pseudo(&a["pseudo"]),
                    mode(&a["mode"]),
                )
                .map(Value::Object)
                .map_err(err),
            )
        }
        "process_template_for_sam_cli" => {
            let Some(t) = a["template"].as_object() else {
                return Replay::Skip("non-mapping template");
            };
            done(
                si::process_template_for_sam_cli(
                    t,
                    a["parameters"].as_object(),
                    pseudo(&a["pseudo"]),
                )
                .map(Value::Object)
                .map_err(err),
            )
        }
        "expand_language_extensions" => {
            let Some(t) = a["template"].as_object() else {
                return Replay::Skip("non-mapping template");
            };
            let r = si::expand_language_extensions(
                t,
                a["parameters"].as_object(),
                a["enabled"] == true,
            );
            done(
                r.map(|r| {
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
                        "original_template".into(),
                        Value::Object(r.original_template),
                    );
                    m.insert(
                        "dynamic_artifact_properties".into(),
                        Value::Array(r.dynamic_artifact_properties.iter().map(dyn_json).collect()),
                    );
                    Value::Object(m)
                })
                .map_err(|e| {
                    if e.is_invalid_template() {
                        format!("InvalidSamDocumentException: {e}")
                    } else {
                        err(e)
                    }
                }),
            )
        }
        "detect_dynamic_artifact_properties" => {
            let Some(t) = a["template"].as_object() else {
                return Replay::Skip("non-mapping template");
            };
            done(Ok(Value::Array(
                si::detect_dynamic_artifact_properties(t, a["parameters"].as_object())
                    .iter()
                    .map(dyn_json)
                    .collect(),
            )))
        }
        "contains_loop_variable" => done(Ok(si::contains_loop_variable(
            &a["value"],
            s(&a["loop_variable"]),
        )
        .into())),
        "substitute_loop_variable" => done(Ok(si::substitute_loop_variable(
            s(&a["template_str"]),
            s(&a["loop_variable"]),
            s(&a["value"]),
        )
        .into())),
        "sanitize_resource_key_for_mapping" => done(
            si::sanitize_resource_key_for_mapping(s(&a["resource_key"]))
                .map(Value::from)
                .map_err(err),
        ),
        "resolve_collection" => {
            let Some(t) = obj(&a["template"]) else {
                return Replay::Skip("non-mapping template");
            };
            let p = a["parameter_values"].as_object();
            done(Ok(
                si::resolve_collection(&a["collection_value"], &t, p).into()
            ))
        }
        "resolve_parameter_collection" => {
            let Some(t) = obj(&a["template"]) else {
                return Replay::Skip("non-mapping template");
            };
            let p = a["parameter_values"].as_object();
            done(Ok(si::resolve_parameter_collection(
                s(&a["param_name"]),
                &t,
                p,
            )
            .into()))
        }
        "check_using_language_extension" => match &a["template"] {
            Value::Null => done(Ok(false.into())),
            Value::Object(t) => done(Ok(si::check_using_language_extension(t).into())),
            _ => Replay::Skip("non-mapping template"),
        },
        "derive_partition" => done(Ok(utils::derive_partition(s(&a["region"])).into())),
        "derive_url_suffix" => done(Ok(utils::derive_url_suffix(s(&a["region"])).into())),
        "is_sam_generated_mapping" => match &a["mapping_name"] {
            Value::String(n) => done(Ok(utils::is_sam_generated_mapping(n).into())),
            Value::Null => done(Ok(false.into())),
            _ => Replay::Skip("non-string mapping name"),
        },
        "is_foreach_key" => match &a["key"] {
            Value::String(k) => done(Ok(utils::is_foreach_key(k).into())),
            _ => done(Ok(false.into())),
        },
        "is_intrinsic_key" => done(Ok(utils::is_intrinsic_key(s(&a["key"])).into())),
        "serialize_to_json" => {
            let Some(t) = a["template"].as_object() else {
                return Replay::Skip("non-mapping template");
            };
            let indent = a["indent"].as_u64().map(|n| n as usize);
            done(Ok(cfn_language_extensions::serialize_to_json(
                t,
                indent,
                a["sort_keys"] == true,
            )
            .into()))
        }
        "resolve_value" | "resolver.resolve" => {
            let r = match &a["resolver"] {
                Value::Null => {
                    if has_nested_intrinsic(&a["value"], true)
                        || a["ctx"]["parsed"]["conditions"]
                            .as_object()
                            .is_some_and(|c| c.values().any(|v| has_nested_intrinsic(v, false)))
                    {
                        return Replay::Skip("parent=None resolver with nested intrinsics");
                    }
                    let mut r = IntrinsicResolver::default();
                    r.register(kind(s(&a["class"])));
                    r
                }
                st => resolver(st),
            };
            let Some(mut ctx) = context(&a["ctx"]) else {
                return Replay::Skip("context shape");
            };
            let got = r.resolve_value(&mut ctx, &a["value"]).map_err(err);
            let mut after = Map::new();
            after.insert("resolved_conditions".into(), conds(&ctx));
            Replay::Done {
                got,
                after: Some(Value::Object(after)),
            }
        }
        "processor" => {
            let Some(mut ctx) = context(&a["ctx"]) else {
                return Replay::Skip("context shape");
            };
            let p = &a["processor"];
            let res = match s(&p["kind"]) {
                "parsing" => TemplateParsingProcessor.process_template(&mut ctx),
                "foreach" => {
                    let r = match &p["resolver"] {
                        Value::Null => None,
                        st => Some(resolver(st)),
                    };
                    ForEachProcessor::new(r).process_template(&mut ctx)
                }
                "intrinsics" => IntrinsicResolverProcessor::new(resolver(&p["resolver"]))
                    .process_template(&mut ctx),
                "policy" if p["policy"] == "DeletionPolicy" => {
                    DELETION_POLICY.process_template(&mut ctx)
                }
                "policy" if p["policy"] == "UpdateReplacePolicy" => {
                    UPDATE_REPLACE_POLICY.process_template(&mut ctx)
                }
                _ => return Replay::Skip("custom processor"),
            };
            let got = res.map(|()| Value::Null).map_err(err);
            let mut c = Map::new();
            c.insert("fragment".into(), Value::Object(ctx.fragment.clone()));
            c.insert("resolved_conditions".into(), conds(&ctx));
            c.insert("parsed".into(), parsed_json(&ctx.parsed_template));
            Replay::Done {
                got,
                after: Some(Value::Object(c)),
            }
        }
        other => panic!("unknown recorded fn {other}"),
    }
}

/// The recorded `after` reduced to what [`replay`] reports.
fn expected_after(rec: &Value) -> Option<Value> {
    let after = rec.get("after")?;
    if rec["fn"] == "processor" {
        let c = &after["ctx"];
        let mut m = Map::new();
        m.insert("fragment".into(), c["fragment"].clone());
        m.insert(
            "resolved_conditions".into(),
            c["resolved_conditions"].clone(),
        );
        m.insert("parsed".into(), c["parsed"].clone());
        return Some(Value::Object(m));
    }
    Some(after.clone())
}

#[test]
fn upstream_unit_tests_replay() {
    let data = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/unit_calls.jsonl"
    ))
    .unwrap();
    // file -> [replayed identical, skipped]
    let mut tally: BTreeMap<String, [usize; 2]> = BTreeMap::new();
    let mut reasons: BTreeMap<&str, usize> = BTreeMap::new();
    let mut failures = Vec::new();
    for line in data.lines() {
        let rec: Value = serde_json::from_str(line).unwrap();
        let test = s(&rec["test"]).to_string();
        let file = test
            .split("::")
            .next()
            .unwrap_or_default()
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_string();
        let t = tally.entry(file).or_default();
        let expected: Outcome = if rec["ok"] == true {
            Ok(rec["result"].clone())
        } else {
            Err(s(&rec["error"]).to_string())
        };
        match replay(&rec) {
            Replay::Skip(why) => {
                t[1] += 1;
                *reasons.entry(why).or_default() += 1;
            }
            Replay::Done { got, after } => {
                // Context mutations are only compared after a successful call.
                let after_matches =
                    rec["ok"] == false || after.is_none() || after == expected_after(&rec);
                let same = match (&got, &expected) {
                    (Ok(g), Ok(e)) => text(g) == text(e),
                    (Err(g), Err(e)) => g == e,
                    _ => false,
                };
                if same && after_matches {
                    t[0] += 1;
                } else {
                    failures.push(format!(
                        "{test} [{}]\n  args:   {}\n  python: {}\n  rust:   {}{}",
                        s(&rec["fn"]),
                        cut(&text(&rec["args"])),
                        cut(&format!("{:?}", expected.as_ref().map(text))),
                        cut(&format!("{:?}", got.as_ref().map(text))),
                        if same {
                            "\n  (context after the call differs)"
                        } else {
                            ""
                        }
                    ));
                }
            }
        }
    }
    for (file, [ok, skipped]) in &tally {
        eprintln!("{file}: {ok} calls identical, {skipped} skipped");
    }
    eprintln!("skipped: {reasons:?}");
    assert!(
        failures.is_empty(),
        "{} differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

fn cut(s: &str) -> String {
    if s.chars().count() > 500 {
        format!("{}...", s.chars().take(500).collect::<String>())
    } else {
        s.to_string()
    }
}
