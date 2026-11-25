//! Hand ports of upstream unit tests whose assertions are not a library call with JSON
//! inputs, so `unit_replay.rs` cannot record them: `test_exceptions.py`,
//! `test_resolve_language_extensions.py`, `test_resolvers_base.py` / `test_condition_resolver.py`
//! (`can_resolve`, `FUNCTION_NAMES`), `test_pipeline.py`, `test_models.py`,
//! `test_foreach_fallback_resolution.py`.

use std::cell::RefCell;
use std::rc::Rc;

use serde_json::{json, Map, Value};

use cfn_language_extensions::models::{
    PseudoParameterValues, ResolutionMode, TemplateProcessingContext,
};
use cfn_language_extensions::pipeline::{ProcessingPipeline, TemplateProcessor};
use cfn_language_extensions::processors::{ForEachProcessor, TemplateParsingProcessor};
use cfn_language_extensions::sam_integration::env_enabled;
use cfn_language_extensions::{
    messages, resolve_language_extensions_enabled, Error, IntrinsicResolver, ResolverKind,
    RESOLVABLE_INTRINSICS, UNRESOLVABLE_INTRINSICS,
};

fn obj(v: Value) -> Map<String, Value> {
    v.as_object().unwrap().clone()
}

// ---- test_exceptions.py

#[test]
fn invalid_template_exception_str_is_the_message() {
    assert_eq!(
        Error::invalid("Test error message").to_string(),
        "Test error message"
    );
    assert_eq!(
        Error::invalid("Simple error").class_name(),
        "InvalidTemplateException"
    );
}

#[test]
fn unresolvable_reference_error_text() {
    for (t, target) in [
        ("Ref", "MyBucket"),
        ("Fn::GetAtt", "MyBucket.Arn"),
        ("Fn::ImportValue", "SharedVpcId"),
    ] {
        let e = Error::unresolvable(t, target);
        assert_eq!(e.to_string(), format!("Cannot resolve {t} to '{target}'"));
        assert_eq!(e.class_name(), "UnresolvableReferenceError");
        let Error::UnresolvableReference {
            reference_type,
            reference_target,
        } = e
        else {
            unreachable!()
        };
        assert_eq!(
            (reference_type.as_str(), reference_target.as_str()),
            (t, target)
        );
    }
}

#[test]
fn public_facing_error_messages() {
    assert_eq!(messages::INTERNAL_FAILURE, "Internal Failure");
    assert_eq!(
        messages::INVALID_INPUT,
        "Invalid input passed to the AWS::LanguageExtensions Transform"
    );
    assert_eq!(
        messages::UNRESOLVED_CONDITIONS,
        "Unable to resolve Conditions section"
    );
    assert_eq!(
        messages::ERROR_PARSING_TEMPLATE,
        "Error parsing the template"
    );
    assert_eq!(
        messages::not_supported_for_policies("AWS::NoValue"),
        "AWS::NoValue is not supported for DeletionPolicy or UpdateReplacePolicy"
    );
    assert_eq!(
        messages::unresolved_policy("DeletionPolicy", "MyResource"),
        "Unsupported expression for DeletionPolicy in resource MyResource"
    );
    assert_eq!(
        messages::resolution_error("MyLambdaFunction"),
        "Error resolving resource MyLambdaFunction in template"
    );
    assert_eq!(
        messages::resolve_type_mismatch("Fn::Length"),
        "Fn::Length resolve value type mismatch"
    );
    assert_eq!(
        messages::invalid_policy_string("DeletionPolicy"),
        "Every DeletionPolicy member must be a string"
    );
    for f in [
        "Fn::Length",
        "Fn::ToJsonString",
        "Fn::FindInMap",
        "Fn::ForEach",
    ] {
        assert_eq!(
            messages::layout_incorrect(f),
            format!("{f} layout is incorrect")
        );
    }
}

// ---- test_resolve_language_extensions.py

#[test]
fn explicit_flag_wins_over_env() {
    assert!(resolve_language_extensions_enabled(Some(true)));
    assert!(!resolve_language_extensions_enabled(Some(false)));
}

#[test]
fn env_values() {
    for v in ["1", "true", "TRUE", "True", "yes", "YES", "Yes", "  true  "] {
        assert!(env_enabled(Some(v)), "{v:?}");
    }
    for v in ["0", "false", "no", "maybe", "", "  ", "2"] {
        assert!(!env_enabled(Some(v)), "{v:?}");
    }
    assert!(!env_enabled(None));
}

// ---- test_resolvers_base.py / test_condition_resolver.py

#[test]
fn can_resolve_and_function_names() {
    let c = ResolverKind::Condition;
    assert_eq!(
        c.function_names(),
        ["Fn::Equals", "Fn::And", "Fn::Or", "Fn::Not", "Condition"]
    );
    for v in [
        json!({"Fn::Equals": ["a", "b"]}),
        json!({"Fn::And": [true, true]}),
        json!({"Fn::Or": [true, false]}),
        json!({"Fn::Not": [true]}),
        json!({"Condition": "C"}),
    ] {
        assert!(c.can_resolve(&v), "{v}");
    }
    assert!(!c.can_resolve(&json!({"Fn::If": ["C", 1, 2]})));
    assert!(!c.can_resolve(&json!("Fn::Equals")));
    assert!(!c.can_resolve(&json!({"Fn::Equals": [1, 1], "Other": 1})));
    assert!(ResolverKind::Length.can_resolve(&json!({"Fn::Length": [1]})));
    assert!(!ResolverKind::Length.can_resolve(&json!({"Fn::Join": ["", []]})));
}

#[test]
fn resolvable_and_unresolvable_sets() {
    for f in [
        "Fn::Length",
        "Fn::ToJsonString",
        "Fn::FindInMap",
        "Fn::If",
        "Fn::Sub",
        "Ref",
    ] {
        assert!(RESOLVABLE_INTRINSICS.contains(&f));
    }
    for f in [
        "Fn::GetAtt",
        "Fn::ImportValue",
        "Fn::GetAZs",
        "Fn::Cidr",
        "Ref",
    ] {
        assert!(UNRESOLVABLE_INTRINSICS.contains(&f));
    }
}

#[test]
fn preserve_function_management() {
    let mut r = IntrinsicResolver::default();
    assert_eq!(
        r.preserve_functions(),
        ["Fn::GetAtt", "Fn::ImportValue", "Fn::GetAZs", "Fn::Cidr"]
    );
    r.add_preserve_function("Fn::Custom")
        .remove_preserve_function("Fn::GetAtt");
    assert!(r.preserve_functions().iter().any(|f| f == "Fn::Custom"));
    assert!(!r.preserve_functions().iter().any(|f| f == "Fn::GetAtt"));
    r.set_preserve_functions(["Fn::Only"]);
    assert_eq!(r.preserve_functions(), ["Fn::Only"]);
}

#[test]
fn unregistered_values_recurse_unchanged() {
    let r = IntrinsicResolver::default();
    let mut ctx = TemplateProcessingContext::new(Map::new());
    let v = json!({"a": [1, {"Fn::Length": [1, 2]}], "b": "x"});
    assert_eq!(r.resolve_value(&mut ctx, &v).unwrap(), v);
}

#[test]
fn preserved_functions_keep_their_shape_in_partial_mode_only() {
    let r = IntrinsicResolver::with_default_resolvers();
    let v = json!({"Fn::GetAtt": ["Res", {"Fn::Join": ["", ["A", "rn"]]}]});
    let mut ctx = TemplateProcessingContext::new(Map::new());
    assert_eq!(
        r.resolve_value(&mut ctx, &v).unwrap(),
        json!({"Fn::GetAtt": ["Res", "Arn"]})
    );
    let mut full = TemplateProcessingContext::new(Map::new()).with_mode(ResolutionMode::Full);
    assert_eq!(
        r.resolve_value(&mut full, &json!({"Ref": "Res"}))
            .unwrap_err()
            .to_string(),
        "Cannot resolve Ref to 'Res'"
    );
}

// ---- test_pipeline.py

struct Recording {
    name: &'static str,
    log: Rc<RefCell<Vec<&'static str>>>,
    fail: bool,
}

impl TemplateProcessor for Recording {
    fn process_template(
        &self,
        ctx: &mut TemplateProcessingContext,
    ) -> cfn_language_extensions::Result<()> {
        self.log.borrow_mut().push(self.name);
        if self.fail {
            return Err(Error::invalid(format!("{} failed", self.name)));
        }
        ctx.fragment.insert(self.name.into(), json!(true));
        Ok(())
    }
}

#[test]
fn pipeline_runs_in_order_and_stops_at_first_error() {
    let log = Rc::new(RefCell::new(Vec::new()));
    let p = |name, fail| -> Box<dyn TemplateProcessor> {
        Box::new(Recording {
            name,
            log: log.clone(),
            fail,
        })
    };
    let ok = ProcessingPipeline::new(vec![p("first", false), p("second", false)]);
    let mut ctx = TemplateProcessingContext::new(Map::new());
    let out = ok.process_template(&mut ctx).unwrap();
    assert_eq!(Value::Object(out), json!({"first": true, "second": true}));
    assert_eq!(ok.len(), 2);

    log.borrow_mut().clear();
    let failing = ProcessingPipeline::new(vec![p("a", false), p("b", true), p("c", false)]);
    let mut ctx = TemplateProcessingContext::new(Map::new());
    assert_eq!(
        failing.process_template(&mut ctx).unwrap_err().to_string(),
        "b failed"
    );
    assert_eq!(*log.borrow(), ["a", "b"]);

    let empty = ProcessingPipeline::new(Vec::new());
    assert!(empty.is_empty());
    let mut ctx = TemplateProcessingContext::new(obj(json!({"Resources": {}})));
    assert_eq!(
        Value::Object(empty.process_template(&mut ctx).unwrap()),
        json!({"Resources": {}})
    );
}

// ---- test_models.py

#[test]
fn context_defaults() {
    let ctx = TemplateProcessingContext::new(Map::new());
    assert_eq!(ctx.resolution_mode, ResolutionMode::Partial);
    assert!(ctx.parameter_values.is_empty());
    assert!(ctx.pseudo_parameters.is_none());
    assert!(ctx.parsed_template.is_none());
    assert!(ctx.resolved_conditions.is_empty());
    assert_eq!(ctx.request_id, "");
}

#[test]
fn pseudo_parameters_derive_partition_and_suffix() {
    let p = PseudoParameterValues::new("cn-north-1", "123456789012");
    assert_eq!(p.get("AWS::Partition"), Some(json!("aws-cn")));
    assert_eq!(p.get("AWS::URLSuffix"), Some(json!("amazonaws.com.cn")));
    assert_eq!(p.get("AWS::StackName"), None);
    let p = PseudoParameterValues {
        partition: Some("aws-custom".into()),
        notification_arns: Some(vec!["arn:a".into()]),
        ..PseudoParameterValues::new("us-east-1", "1")
    };
    assert_eq!(p.get("AWS::Partition"), Some(json!("aws-custom")));
    assert_eq!(p.get("AWS::NotificationARNs"), Some(json!(["arn:a"])));
    assert_eq!(p.get("AWS::AccountId"), Some(json!("1")));
}

// ---- test_foreach_fallback_resolution.py: no resolver, collections are used as written

#[test]
fn foreach_without_resolver_uses_static_lists_and_rejects_refs() {
    let run = |coll: Value| {
        let mut ctx = TemplateProcessingContext::new(obj(json!({
            "Resources": {"Fn::ForEach::L": ["N", coll, {"R${N}": {"Type": "T"}}]}
        })))
        .with_parameters(obj(json!({"Names": "A,B,C"})));
        TemplateParsingProcessor.process_template(&mut ctx).unwrap();
        ForEachProcessor::new(None)
            .process_template(&mut ctx)
            .map(|()| Value::Object(ctx.fragment.clone()))
    };
    assert_eq!(
        run(json!(["A", "B"])).unwrap(),
        json!({"Resources": {"RA": {"Type": "T"}, "RB": {"Type": "T"}}})
    );
    // `_resolve_collection` returns `{"Ref": "Names"}` unchanged; not a list -> layout.
    assert_eq!(
        run(json!({"Ref": "Names"})).unwrap_err().to_string(),
        "Fn::ForEach::L layout is incorrect"
    );
}
