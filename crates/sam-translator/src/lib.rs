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

    fn invalid_document(r: Result<Value, TransformError>) -> String {
        match r {
            Err(TransformError::InvalidDocument(d)) => d.joined_message(),
            other => panic!("expected InvalidDocument, got {other:?}"),
        }
    }

    /// Review r5 finding 2: a falsy `Route53.HostedZoneId` with no `HostedZoneName`
    /// translates as upstream (`zone = None`; the group keeps the falsy id).
    #[test]
    fn falsy_hosted_zone_id_translates_like_upstream() {
        for zone in [json!(""), json!({}), json!([])] {
            let out = run(
                json!({"Resources": {"MyApi": {"Type": "AWS::Serverless::Api",
                "Properties": {"StageName": "Prod", "Domain": {"DomainName": "d.example.com",
                    "CertificateArn": "arn:aws:acm:us-east-1:1:certificate/x",
                    "Route53": {"HostedZoneId": zone.clone()}}}}}}),
            )
            .unwrap();
            let g = &out["Resources"]["RecordSetGroup"]["Properties"];
            assert_eq!(g["HostedZoneId"], zone);
            assert_eq!(g["RecordSets"][0]["Name"], "d.example.com");
        }
    }

    /// Review r5 finding 3: `RequestParameters: [{}]` (upstream: StopIteration).
    #[test]
    fn empty_request_parameter_map_is_an_error() {
        let msg = invalid_document(run(json!({"Resources": {"F": {
            "Type": "AWS::Serverless::Function", "Properties": {
                "Runtime": "python3.13", "Handler": "i.h", "CodeUri": "s3://b/k",
                "Events": {"E": {"Type": "Api", "Properties": {
                    "Path": "/p", "Method": "get", "RequestParameters": [{}]}}}}}}})));
        assert!(msg.contains("Event with id [E] is invalid. Invalid value for 'RequestParameters' property. Keys must be"), "{msg}");
    }

    /// Review r5 finding 4: a non-dict `x-amazon-apigateway-policy` in the body
    /// (upstream: TypeError).
    #[test]
    fn non_dict_body_policy_is_an_error() {
        let msg = invalid_document(run(json!({"Resources": {"MyApi": {
            "Type": "AWS::Serverless::Api", "Properties": {"StageName": "Prod",
                "DefinitionBody": {"swagger": "2.0", "paths": {},
                    "x-amazon-apigateway-policy": ["x"]},
                "Auth": {"ResourcePolicy": {"CustomStatements": [{"Effect": "Allow"}]}}}}}})));
        assert!(
            msg.contains("Value of 'x-amazon-apigateway-policy' must be a dictionary."),
            "{msg}"
        );
    }

    /// Review r5 finding 5: a self-referential parameter default used to overflow the
    /// stack (abort); upstream raises RecursionError. Runs on a test thread's 2 MiB stack.
    #[test]
    fn self_referential_parameter_default_is_an_error() {
        let msg = invalid_document(run(json!({
            "Parameters": {"P": {"Type": "String", "Default": [{"Ref": "P"}]}},
            "Resources": {"MyApi": {"Type": "AWS::Serverless::Api", "Properties": {
                "StageName": "Prod", "Domain": {"Policy": {"Statement": [{"Condition": {
                    "StringNotEquals": {"aws:SourceVpce": {"Ref": "P"}}}}]}}}}}})));
        assert!(msg.contains("nested too deeply"), "{msg}");
    }

    /// Review r5 finding 6: GraphQLApi has `validate_setattr = False` upstream, so an
    /// unknown property is ignored and `Properties: {Fn::If: ...}` reports the missing
    /// required property instead.
    #[test]
    fn graphql_api_ignores_unknown_properties_like_upstream() {
        let out = run(
            json!({"Resources": {"G": {"Type": "AWS::Serverless::GraphQLApi",
            "Properties": {"SchemaInline": "type Query { a: String }",
                "Auth": {"Type": "API_KEY"}, "SchemaInline2": "x"}}}}),
        )
        .unwrap();
        assert_eq!(out["Resources"]["G"]["Type"], "AWS::AppSync::GraphQLApi");
        let msg = invalid_document(run(json!({
            "Conditions": {"C": {"Fn::Equals": ["a", "a"]}},
            "Resources": {"G": {"Type": "AWS::Serverless::GraphQLApi", "Properties": {
                "Fn::If": ["C", {"SchemaInline": "x"}, {"Ref": "AWS::NoValue"}]}}}})));
        assert_eq!(msg, "Invalid Serverless Application Specification document. Number of errors found: 1. Resource with id [G] is invalid. Missing required property 'Auth'.");
    }

    /// Review r5 finding 7 (`dup6_CompleteItem_Zed_False`): events that tie in
    /// `order_events` run in the Events `Py27Dict`'s order, which ImplicitRestApiPlugin's
    /// `Events.update(api_events)` reorders (a key-table resize). Upstream blames
    /// CompleteItem; insertion order blamed Zed.
    #[test]
    fn tied_events_follow_py27_order_after_implicit_api_update() {
        let ev = |path: &str, method: &str| json!({"Type": "Api", "Properties": {"Path": path, "Method": method}});
        let msg = invalid_document(run(json!({"Resources": {"F": {
            "Type": "AWS::Serverless::Function", "Properties": {
                "Runtime": "python3.13", "Handler": "i.h", "CodeUri": "s3://b/k",
                "Events": {"CompleteItem": ev("/c", "post"), "Other": ev("/o", "get"),
                    "Zed": ev("/c", "post")}}}}})));
        assert!(msg.contains("Event with id [CompleteItem] is invalid. API method \"post\" defined multiple times for path \"/c\"."), "{msg}");
    }

    fn function(events: Value) -> Value {
        json!({"Type": "AWS::Serverless::Function", "Properties": {"CodeUri": "s3://b/k.zip",
            "Handler": "index.handler", "Runtime": "python3.12", "Events": events}})
    }

    fn deployment_ids(out: &Value) -> Vec<&str> {
        let res = out["Resources"].as_object().unwrap();
        res.iter()
            .filter(|(_, r)| r["Type"] == "AWS::ApiGateway::Deployment")
            .map(|(k, _)| k.as_str())
            .collect()
    }

    /// r30 P1 (`repro/p1min/p1_deployment_id.yaml`): ImplicitHttpApiPlugin adds
    /// `ServerlessHttpApi` to the Resources `Py27Dict` (a resize here) and removes it again.
    /// The resize puts `Ad` before `Cc`, so `securityDefinitions` (AWS_IAM) enters the swagger
    /// before `x-amazon-apigateway-policy` (ResourcePolicy), which changes `str(swagger)`.
    /// Python 1.118.0 gives 30e93f2ebb; sam-rs 0.1.2 gave 6c4750e063.
    #[test]
    fn implicit_http_api_insert_reorders_resources_like_upstream() {
        let ev = |path: &str, auth: Value| json!({"E": {"Type": "Api", "Properties": {"Path": path, "Method": "get", "Auth": auth}}});
        let out = run(json!({"Transform": "AWS::Serverless-2016-10-31", "Resources": {
            "Cc": function(ev("/items", json!({"ResourcePolicy": {"IpRangeBlacklist": ["9.9.9.9"]}}))),
            "Ad": function(ev("/x", json!({"Authorizer": "AWS_IAM"}))),
            "Eg": {"Type": "AWS::S3::Bucket"},
            "Bd": {"Type": "AWS::SNS::Topic"}}}))
        .unwrap();
        assert_eq!(
            deployment_ids(&out),
            ["ServerlessRestApiDeployment30e93f2ebb"]
        );
    }

    /// r30 P1 (`repro/p1min/p1_httpapi_tags.yaml`): after the `ServerlessHttpApi` insert the
    /// plugin visits FSb before FRh, so FRh's tags are propagated last and win, as in Python
    /// 1.118.0 (`fn` "1"; sam-rs 0.1.2 gave "2").
    #[test]
    fn implicit_http_api_propagated_tags_follow_py27_order() {
        let f = |n: &str, rest: bool| {
            let mut events = json!({"H": {"Type": "HttpApi",
                "Properties": {"Path": format!("/p{n}"), "Method": "get"}}});
            if rest {
                events["R"] = json!({"Type": "Api",
                    "Properties": {"Path": format!("/r{n}"), "Method": "get"}});
            }
            let mut r = function(events);
            r["Properties"]["Tags"] = json!({"fn": n});
            r["Properties"]["PropagateTags"] = json!(true);
            r["Properties"]["Handler"] = json!("h");
            r
        };
        let out = run(
            json!({"Transform": "AWS::Serverless-2016-10-31", "Resources": {
            "Bucket": {"Type": "AWS::S3::Bucket"},
            "FRi": f("0", false), "FRh": f("1", true), "FSb": f("2", false)}}),
        )
        .unwrap();
        let res = &out["Resources"];
        assert_eq!(
            res["ServerlessHttpApiApiGatewayDefaultStage"]["Properties"]["Tags"]["fn"],
            "1"
        );
        assert_eq!(
            res["ServerlessHttpApi"]["Properties"]["Body"]["tags"][0]
                ["x-amazon-apigateway-tag-value"],
            "1"
        );
    }

    /// r31 (`analysis/r31-resource-order-data/repro/conn_merge_order.yaml`): the embedded
    /// connectors are merged into the Resources `Py27Dict` (`resources.update(..)`,
    /// translator.py:149). Sixteen new keys presize the table, which puts TW before AW, so
    /// AWS_IAM's `securityDefinitions` enters the swagger first. Python 1.118.0 gives
    /// 269a0f4744; sam-rs 0.1.2 gave ae9e8bd9fc.
    #[test]
    fn embedded_connectors_merge_reorders_resources_like_upstream() {
        let ev = |path: &str, auth: Value| json!({"E": {"Type": "Api", "Properties": {"Path": path, "Method": "get", "Auth": auth}}});
        let mut src = function(Value::Null);
        src["Properties"].as_object_mut().unwrap().remove("Events");
        src["Connectors"] = (0..16)
            .map(|k| {
                let c =
                    json!({"Properties": {"Destination": {"Id": "Q"}, "Permissions": ["Write"]}});
                (format!("C{k}"), c)
            })
            .collect::<Map<String, Value>>()
            .into();
        let out = run(json!({"Transform": "AWS::Serverless-2016-10-31", "Resources": {
            "AW": function(ev("/items", json!({"ResourcePolicy": {"IpRangeBlacklist": ["9.9.9.9"]}}))),
            "TW": function(ev("/x", json!({"Authorizer": "AWS_IAM"}))),
            "Q": {"Type": "AWS::SQS::Queue"},
            "Fn": src}}))
        .unwrap();
        assert_eq!(
            deployment_ids(&out),
            ["ServerlessRestApiDeployment269a0f4744"]
        );
        assert_eq!(
            out["Resources"]["FnC15Policy"]["Type"],
            "AWS::IAM::ManagedPolicy"
        );
    }

    /// r31 (`analysis/r31-resource-order-data/repro/sar_order.yaml`): upstream converts
    /// Resources to a `Py27Dict` in `transform()`, before ServerlessAppPlugin, so the plugin
    /// meets POL before HLI. Two applications with the same (invalid) location share one
    /// error, raised under the logical id seen first: POL in Python 1.118.0, HLI in 0.1.2.
    #[test]
    fn serverless_app_plugin_iterates_resources_in_py27_order() {
        let app = json!({"Type": "AWS::Serverless::Application", "Properties": {"Location": {
            "ApplicationId": "{{resolve:ssm:/x}}", "SemanticVersion": "1.0.0"}}});
        let msg = invalid_document(run(json!({"Transform": "AWS::Serverless-2016-10-31",
            "Resources": {"HLI": app.clone(), "POL": app,
                "ExM": {"Type": "AWS::Serverless::Api", "Properties": {"StageName": "s",
                    "DefinitionBody": {"swagger": "2.0",
                        "info": {"title": "t", "version": "1"}, "paths": {}}}}}})));
        assert_eq!(
            msg,
            "Invalid Serverless Application Specification document. Number of errors found: 1. \
             Resource with id [POL] is invalid. Serverless Application Repostiory does not \
             support dynamic reference in 'ApplicationId' property."
        );
    }

    /// r31 (`analysis/r31-resource-order-data/repro/auth_order.yaml`): the CLI providers run
    /// the before-transform plugins the way `SamTranslatorWrapper.run_plugins` does, with no
    /// `to_py27_compatible_template`, so Resources keep their plain insertion order (and
    /// `sam deploy` lists functions without auth in template order: TqV, LYS, XPH, as
    /// aws-sam-cli 1.174.1; 0.1.2 gave XPH, LYS, TqV).
    #[test]
    fn plugin_chain_alone_keeps_plain_resource_order() {
        let f = |k: u8| {
            let mut r = function(json!({"E": {"Type": "Api",
                "Properties": {"Path": format!("/p{k}"), "Method": "get"}}}));
            r["Properties"]["CodeUri"] = json!(".");
            r
        };
        let mut t = json!({"Transform": "AWS::Serverless-2016-10-31", "Resources": {
            "TqV": f(0), "LYS": f(1), "XPH": f(2),
            "ADX": {"Type": "AWS::Serverless::Api", "Properties": {"StageName": "s"}}}});
        let mut api = resources::api_state::State::default();
        plugins::before_transform_template(&mut t, &Map::new(), &mut api).unwrap();
        let ids: Vec<&String> = t["Resources"].as_object().unwrap().keys().collect();
        assert_eq!(ids, ["TqV", "LYS", "XPH", "ADX", "ServerlessRestApi"]);
    }

    /// An `AWS::Serverless::HttpApi` `H` next to a function with a REST `Api` event, so
    /// upstream's `to_py27_compatible_template` makes H's Properties `Py27Dict`s.
    fn converted_http_api(props: Value, globals: Option<Value>) -> Result<Value, TransformError> {
        let mut rf = function(json!({"R": {"Type": "Api",
            "Properties": {"Path": "/r", "Method": "get"}}}));
        rf["Properties"]["Handler"] = json!("h");
        let mut t = json!({"Transform": "AWS::Serverless-2016-10-31", "Resources": {
            "Rf": rf, "H": {"Type": "AWS::Serverless::HttpApi", "Properties": props}}});
        if let Some(g) = globals {
            t["Globals"] = g;
        }
        run(t)
    }

    fn body_tag_names(out: &Value) -> Vec<&str> {
        out["Resources"]["H"]["Properties"]["Body"]["tags"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect()
    }

    /// r31 (`analysis/r31-resource-order-data/repro/http/`): a converted HttpApi's dicts run
    /// in Python 2.7 order. `httpapi:createdBy` is added to the Tags `Py27Dict`, so the
    /// OpenAPI `tags` list follows its table; with a Globals.HttpApi Tags the merged dict is
    /// plain (global keys, then the local ones in Py27 order). Expected values are Python
    /// 1.118.0's; sam-rs 0.1.2 kept insertion order everywhere.
    #[test]
    fn converted_http_api_dicts_follow_py27_order() {
        let out = converted_http_api(json!({"Tags": {"tPY7kS": "v0"}}), None).unwrap();
        assert_eq!(body_tag_names(&out), ["httpapi:createdBy", "tPY7kS"]);
        let out = converted_http_api(
            json!({"Tags": {"tW": "v0", "tG": "v1", "a1": "x"}}),
            Some(json!({"HttpApi": {"Tags": {"g": "1"}}})),
        )
        .unwrap();
        assert_eq!(
            body_tag_names(&out),
            ["g", "a1", "tW", "tG", "httpapi:createdBy"]
        );

        let err = |props: Value| invalid_document(converted_http_api(props, None));
        let one = |m: &str| {
            format!("Invalid Serverless Application Specification document. Number of errors found: 1. Resource with id [H] is invalid. {m}")
        };
        assert_eq!(
            err(json!({"CorsConfiguration": {"kd": 1, "j7s8S": 1, "jqcbn": 1}})),
            one("Invalid key 'jqcbn' for 'Cors' property.")
        );
        assert_eq!(
            err(json!({"XwWDtkw": 1, "XjD": 1, "XaxHK": 1, "Xa1": 1, "XIOq": 1})),
            one("property XjD not defined for resource of type AWS::Serverless::HttpApi")
        );
        let oidc = json!({"OpenIdConnectUrl": "x"});
        assert_eq!(
            err(json!({"Auth": {"Authorizers": {"u": oidc, "Q2": oidc, "eM": oidc,
                "Y": oidc, "XU": oidc}}})),
            one("'OpenIdConnectUrl' is no longer a supported property for authorizer 'eM'. Please refer to the AWS SAM documentation.")
        );
    }

    /// r31 (`analysis/r31-resource-order-data/repro/restore_*.yaml`): with no implicit API
    /// event, the implicit-API plugins put back a user-defined `ServerlessRestApi` /
    /// `ServerlessHttpApi` from `copy.deepcopy` of it, so its `Py27Dict`s are re-added in
    /// iteration order. REST: the swagger's paths reorder and the Deployment id is
    /// 355d01a972, as in Python 1.118.0 (0.1.2: 023537df29). HttpApi: its Tags stay a
    /// `Py27Dict` and list as Python does (0.1.2 treated them as plain: Env, Team, createdBy).
    #[test]
    fn restored_implicit_api_ids_are_deep_copies() {
        let out = run(
            json!({"Transform": "AWS::Serverless-2016-10-31", "Resources": {
            "ServerlessRestApi": {"Type": "AWS::Serverless::Api", "Properties": {
                "StageName": "s",
                "DefinitionBody": {"paths": {"/X": {}, "/rTDA": {}, "/pU3C": {}}}}}}}),
        )
        .unwrap();
        assert_eq!(
            deployment_ids(&out),
            ["ServerlessRestApiDeployment355d01a972"]
        );

        let out = run(
            json!({"Transform": "AWS::Serverless-2016-10-31", "Resources": {
            "ServerlessHttpApi": {"Type": "AWS::Serverless::HttpApi",
                "Properties": {"Tags": {"Env": "v", "Team": "v"}}},
            "Api": {"Type": "AWS::Serverless::Api", "Properties": {"StageName": "s"}}}}),
        )
        .unwrap();
        let tags: Vec<&str> = out["Resources"]["ServerlessHttpApi"]["Properties"]["Body"]["tags"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(tags, ["httpapi:createdBy", "Env", "Team"]);
    }
}
