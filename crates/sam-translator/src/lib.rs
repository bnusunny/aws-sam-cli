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

#[cfg(test)]
mod tests {
    use super::*;
    use sam_common::aws::iam::FixtureManagedPolicies;
    use sam_common::aws::sar::FixtureServerlessRepo;
    use sam_common::aws::StaticAwsContext;
    use serde_json::json;

    fn run(input: Value) -> Result<Value, TransformError> {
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
        transform(input, &Map::new(), &ctx)
    }

    #[test]
    fn plain_cfn_passes_through_without_transform() {
        let out = run(json!({"Transform": "AWS::Serverless-2016-10-31",
            "Resources": {"B": {"Type": "AWS::S3::Bucket"}}}))
        .unwrap();
        assert!(out.get("Transform").is_none());
        assert_eq!(out["Resources"]["B"]["Type"], "AWS::S3::Bucket");
    }

    /// Review finding (fuzz case m1_0602): a generated condition with a non-map
    /// `Conditions` section is a template error, not a panic.
    #[test]
    fn non_map_conditions_is_an_error() {
        let dest = json!({"Fn::If": ["C", "arn:aws:sqs:us-east-1:1:q", {"Ref": "AWS::NoValue"}]});
        let r = run(json!({
            "Conditions": "${",
            "Resources": {"F": {"Type": "AWS::Serverless::Function", "Properties": {
                "Handler": "h", "Runtime": "python3.12", "CodeUri": "s3://b/k",
                "EventInvokeConfig": {"DestinationConfig": {
                    "OnSuccess": {"Type": "SQS", "Destination": dest}}}}}}
        }));
        let Err(TransformError::InvalidDocument(d)) = r else {
            panic!("expected InvalidDocument, got {r:?}");
        };
        assert!(d
            .joined_message()
            .contains("'Conditions' section must be a map."));
    }
}
