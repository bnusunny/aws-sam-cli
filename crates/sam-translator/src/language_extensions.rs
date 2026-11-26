//! The `AWS::LanguageExtensions` prelude SAM CLI runs before the SAM transform
//! (`SamTemplateValidator.get_translated_template_if_valid`, `sam validate
//! --language-extensions`). The transform itself does not expand language extensions;
//! callers run this first, then [`crate::transform`] on the result. The expansion lives
//! in the `cfn-language-extensions` crate.

use serde_json::{Map, Value};

/// `expand_language_extensions(template, {**DEFAULT_PSEUDO_PARAM_VALUES,
/// **parameter_overrides}, enabled=enabled)`: the expanded template when the template
/// declares `AWS::LanguageExtensions` and `enabled`, else `doc` unchanged. The error is
/// upstream's `InvalidSamDocumentException` text (`str(InvalidTemplateException)`).
pub fn expand_before_transform(
    doc: Value,
    parameter_overrides: &Map<String, Value>,
    enabled: bool,
) -> Result<Value, String> {
    let Value::Object(template) = doc else {
        return Ok(doc);
    };
    let r = cfn_language_extensions::sam_integration::expand_for_sam_cli(
        &template,
        parameter_overrides,
        enabled,
    )
    .map_err(|e| e.to_string())?;
    Ok(Value::Object(if r.had_language_extensions {
        r.expanded_template
    } else {
        template
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{transform, AllFeaturesOff, TransformContext};
    use sam_common::aws::iam::FixtureManagedPolicies;
    use sam_common::aws::sar::FixtureServerlessRepo;
    use sam_common::aws::StaticAwsContext;
    use serde_json::json;

    fn template() -> Value {
        json!({
            "Transform": ["AWS::LanguageExtensions", "AWS::Serverless-2016-10-31"],
            "Resources": {"Fn::ForEach::Fns": ["Name", ["Alpha", "Beta"], {
                "${Name}Function": {"Type": "AWS::Serverless::Function", "Properties": {
                    "Handler": "app.handler", "Runtime": "python3.12", "CodeUri": "s3://b/${Name}.zip",
                    "MemorySize": {"Fn::Length": [1, 2, 3]}
                }}
            }]}
        })
    }

    #[test]
    fn expands_then_transforms() {
        let doc = expand_before_transform(template(), &Map::new(), true).unwrap();
        let aws = StaticAwsContext::new("us-east-1");
        let policies = FixtureManagedPolicies::for_partition("aws");
        let sar = FixtureServerlessRepo::new();
        let ctx = TransformContext {
            aws: &aws,
            managed_policies: &policies,
            sar: &sar,
            feature_toggle: &AllFeaturesOff,
            passthrough_metadata: false,
            non_string_keys: None,
        };
        let out = transform(doc, &Map::new(), &ctx).unwrap();
        let f = &out["Resources"]["AlphaFunction"];
        assert_eq!(f["Type"], "AWS::Lambda::Function");
        assert_eq!(f["Properties"]["MemorySize"], 3);
        assert_eq!(f["Properties"]["Code"]["S3Key"], "Alpha.zip");
        assert!(out["Resources"].get("BetaFunctionRole").is_some());
    }

    #[test]
    fn disabled_or_undeclared_is_unchanged() {
        assert_eq!(
            expand_before_transform(template(), &Map::new(), false).unwrap(),
            template()
        );
        let plain = json!({"Resources": {"Fn::ForEach::X": []}});
        assert_eq!(
            expand_before_transform(plain.clone(), &Map::new(), true).unwrap(),
            plain
        );
    }

    #[test]
    fn expansion_errors_carry_upstream_text() {
        let bad =
            json!({"Transform": "AWS::LanguageExtensions", "Resources": {"Fn::ForEach::X": ["a"]}});
        assert_eq!(
            expand_before_transform(bad, &Map::new(), true).unwrap_err(),
            "Fn::ForEach::X layout is incorrect"
        );
    }
}
