//! Port of `aws-sam-translator` (the SAM transform).
//!
//! Pipeline, as upstream `samtranslator.translator.translator.Translator.translate`:
//! parse -> plugins (globals, implicit API, policy templates, ...) -> per-resource
//! `to_cloudformation` -> plugin `after_transform` -> CloudFormation template.
//!
//! Upstream: `samtranslator/{translator,parser,model,plugins,intrinsics,policy_template_processor,swagger,open_api}`.

use sam_template::Template;
use serde_json::Value;

#[derive(Debug, thiserror::Error)]
pub enum TranslateError {
    /// Upstream `InvalidDocumentException`: one or more resources are invalid.
    #[error("invalid SAM document: {0}")]
    InvalidDocument(String),
    #[error("resource type {0} is not yet supported by sam-rs")]
    Unsupported(String),
}

/// Context the transform needs from outside the template (upstream `translate(sam_template,
/// parameter_values, feature_toggle, passthrough_metadata)` plus the boto session region).
#[derive(Debug, Clone, Default)]
pub struct TranslateOptions {
    pub region: Option<String>,
    pub partition: Option<String>,
    pub parameter_values: serde_json::Map<String, Value>,
}

/// Translate a SAM template to CloudFormation.
pub fn translate(
    template: &Template,
    _options: &TranslateOptions,
) -> Result<Value, TranslateError> {
    if let Some((_, r)) = template
        .resources
        .iter()
        .find(|(_, r)| r.kind.starts_with("AWS::Serverless::"))
    {
        return Err(TranslateError::Unsupported(r.kind.clone()));
    }
    // A template with no SAM resources passes through unchanged (upstream behaviour once
    // the Transform key is stripped).
    let mut out = serde_json::to_value(template)
        .map_err(|e| TranslateError::InvalidDocument(e.to_string()))?;
    if let Some(obj) = out.as_object_mut() {
        obj.remove("Transform");
        obj.remove("Globals");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_cfn_passes_through_without_transform() {
        let t = Template::from_json(
            r#"{"Transform":"AWS::Serverless-2016-10-31",
                "Resources":{"B":{"Type":"AWS::S3::Bucket"}}}"#,
        )
        .unwrap();
        let out = translate(&t, &TranslateOptions::default()).unwrap();
        assert!(out.get("Transform").is_none());
        assert_eq!(out["Resources"]["B"]["Type"], "AWS::S3::Bucket");
    }

    #[test]
    fn serverless_resources_are_unsupported_for_now() {
        let t = Template::from_json(r#"{"Resources":{"F":{"Type":"AWS::Serverless::Function"}}}"#)
            .unwrap();
        assert!(matches!(
            translate(&t, &TranslateOptions::default()),
            Err(TranslateError::Unsupported(_))
        ));
    }
}
