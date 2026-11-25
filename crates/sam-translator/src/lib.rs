//! Port of `aws-sam-translator` (the SAM transform).
//!
//! Pipeline, as upstream `samtranslator.translator.translator.Translator.translate`:
//! parse -> plugins (globals, implicit API, policy templates, ...) -> per-resource
//! `to_cloudformation` -> plugin `after_transform` -> CloudFormation template.
//!
//! Upstream: `samtranslator/{translator,parser,model,plugins,intrinsics,policy_template_processor,swagger,open_api}`.

pub mod deployment_preference;
pub mod error;
pub mod eventsources;
pub mod intrinsics;
pub mod model;
pub mod plugins;
pub mod policies;
pub mod pyrepr;
pub mod resources;
pub mod translator;
pub mod util;

use sam_common::aws::{AwsContext, ManagedPolicyLoader, ServerlessRepo};
use sam_template::Template;
use serde_json::{Map, Value};

pub use error::{Cause, InvalidDocument};

/// Upstream `FeatureToggle.is_enabled`. Off by default; `feature_toggle_*` fixtures run
/// with every feature on.
pub trait FeatureToggle: Send + Sync {
    fn is_enabled(&self, feature_name: &str) -> bool;
}

/// Every feature off (upstream `FeatureToggleDefaultConfigProvider`).
#[derive(Debug, Clone, Copy, Default)]
pub struct AllFeaturesOff;

impl FeatureToggle for AllFeaturesOff {
    fn is_enabled(&self, _: &str) -> bool {
        false
    }
}

/// Every feature on (the `MagicMock` upstream uses for `feature_toggle_*` cases).
#[derive(Debug, Clone, Copy, Default)]
pub struct AllFeaturesOn;

impl FeatureToggle for AllFeaturesOn {
    fn is_enabled(&self, _: &str) -> bool {
        true
    }
}

/// Everything [`transform`] needs from outside the template. All AWS access goes
/// through these traits, so the transform is pure and needs no async runtime.
pub struct TransformContext<'a> {
    /// Region (and so partition) the template is transformed for.
    pub aws: &'a dyn AwsContext,
    pub managed_policies: &'a dyn ManagedPolicyLoader,
    pub sar: &'a dyn ServerlessRepo,
    pub feature_toggle: &'a dyn FeatureToggle,
    /// Upstream `passthrough_metadata`.
    pub passthrough_metadata: bool,
    /// Mapping keys of `input` that were not strings in the source YAML
    /// ([`sam_template::yaml::load_keyed`]); `None` when every key was a string (JSON).
    /// Upstream sees the int `0` as a resource id and rejects it as not alphanumeric.
    pub non_string_keys: Option<&'a sam_template::NonStringKeys>,
}

/// Why [`transform`] produced no template.
#[derive(Debug, thiserror::Error)]
pub enum TransformError {
    /// Upstream `InvalidDocumentException`.
    #[error("{0}")]
    InvalidDocument(InvalidDocument),
    /// Not ported yet; counts as a failure everywhere.
    #[error("not yet implemented in sam-rs: {0}")]
    NotImplemented(String),
}

/// Upstream `samtranslator.translator.transform.transform(input_fragment,
/// parameter_values, managed_policy_loader, feature_toggle, passthrough_metadata)`.
///
/// This is the contract the conformance runner and `sam validate`/`build` call.
pub fn transform(
    input: Value,
    parameter_values: &Map<String, Value>,
    ctx: &TransformContext<'_>,
) -> Result<Value, TransformError> {
    match translator::translate(input, parameter_values, ctx) {
        Ok(v) => Ok(v),
        Err(error::Error::Document(d)) => Err(TransformError::InvalidDocument(d)),
        Err(error::Error::Cause(c)) => {
            Err(TransformError::InvalidDocument(InvalidDocument::new(vec![
                c,
            ])))
        }
        Err(error::Error::NotImplemented(m)) => Err(TransformError::NotImplemented(m)),
    }
}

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
