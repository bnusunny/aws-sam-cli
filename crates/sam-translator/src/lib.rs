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

    /// Review r5 finding 1: an HttpApi event writing into an `AWS::Serverless::Api`. The
    /// expected Deployment ids are upstream 1.118.0's (`r5/oracle/hash_oracle.py`); `flat`
    /// hashes `{u'paths': {u'/p': {u'get': {u'x': 1}}, u'/h': {...}}, u'openapi': u'3.0.1'}`.
    #[test]
    fn httpapi_event_into_rest_api_deployment_id_matches_upstream() {
        let auth = json!({"DefaultAuthorizer": "T",
            "Authorizers": {"T": {"FunctionArn": "arn:aws:lambda:us-east-1:1:function:a"}}});
        let x4 = json!({"a3": 1, "/5": 2, "917": 3, "k16": 4});
        let cases = [
            (
                "flat",
                json!({"/p": {"get": {"x": 1}}}),
                json!({}),
                false,
                None,
                "db0e55df7a",
            ),
            (
                "dict4uni",
                json!({"/p": {"get": {"x": {"a3": 1, "/5": 2, "917": 3, "ключ16": 4}}}}),
                json!({}),
                false,
                None,
                "c5989f953b",
            ),
            (
                "n31b",
                json!({}),
                json!({"PayloadFormatVersion": "1.0"}),
                true,
                None,
                "f3ababb395",
            ),
            (
                "all",
                json!({"/p": {"get": {"x": x4}}}),
                json!({"Path": "/h/{id}", "PayloadFormatVersion": "1.0", "TimeoutInMillis": 5000,
                    "Auth": {"AuthorizationScopes": ["s"]}}),
                true,
                Some(auth),
                "cb5e370a5f",
            ),
        ];
        for (name, paths, extra, condition, api_auth, want) in cases {
            let mut ev = json!({"ApiId": {"Ref": "Api"}, "Path": "/h", "Method": "get"});
            ev.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let mut func = json!({"Type": "AWS::Serverless::Function", "Properties": {
                "Runtime": "python3.13", "Handler": "i.h", "CodeUri": "s3://b/k",
                "Events": {"H": {"Type": "HttpApi", "Properties": ev}}}});
            if condition {
                func["Condition"] = json!("C");
            }
            let mut api = json!({"StageName": "s",
                "DefinitionBody": {"openapi": "3.0.1", "paths": paths}});
            if let Some(a) = api_auth {
                api["Auth"] = a;
            }
            let out = run(json!({"Conditions": {"C": {"Fn::Equals": ["a", "a"]}},
                "Resources": {"Api": {"Type": "AWS::Serverless::Api", "Properties": api},
                    "Fn": func}}))
            .unwrap();
            let id = format!("ApiDeployment{want}");
            assert!(out["Resources"].get(&id).is_some(), "{name}: no {id}");
        }
    }
}
