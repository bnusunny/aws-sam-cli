//! `hooks/prepare/property_builder.py`: Terraform planned values -> CFN properties.

use indexmap::IndexMap;
use serde_json::{json, Map, Value};

use crate::constants::*;
use crate::error::PrepareError;
use crate::linking::resolve_resource_attribute;
use crate::pyfmt::{truthy, truthy_opt, type_repr};
use crate::types::{ModuleArena, Resolved, TfResource};

type Result<T> = std::result::Result<T, PrepareError>;

/// The `S3Bucket_config_value` / `S3Key_config_value` / `S3ObjectVersion_config_value`
/// entries `_build_code_property` puts in a Code dict. They hold configuration references
/// (not JSON), so they are kept beside the CFN resource instead of inside it.
pub type CodeConfigValues = IndexMap<String, Vec<Resolved>>;

/// One `PropertyBuilder`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Builder {
    /// `_get_property_extractor(name)`.
    Extract(&'static str),
    /// `_build_code_property`.
    Code,
    /// `_build_lambda_function_environment_property`.
    Environment,
    /// `_build_lambda_function_image_config_property`.
    ImageConfig,
    /// `_build_capacity_provider_config_property`.
    CapacityProviderConfig,
    /// `_get_json_body`.
    JsonBody,
    /// `_get_cors_v2_api`.
    CorsV2,
}

/// `ResourceTranslator`.
#[derive(Debug)]
pub struct ResourceTranslator {
    pub cfn_name: &'static str,
    pub property_builder_mapping: &'static [(&'static str, Builder)],
}

use Builder::Extract as E;

const LAMBDA_FUNCTION: &[(&str, Builder)] = &[
    ("FunctionName", E("function_name")),
    ("Architectures", E("architectures")),
    ("Environment", Builder::Environment),
    ("Code", Builder::Code),
    ("Handler", E("handler")),
    ("PackageType", E("package_type")),
    ("Runtime", E("runtime")),
    ("Layers", E("layers")),
    ("Timeout", E("timeout")),
    ("MemorySize", E("memory_size")),
    ("ImageConfig", Builder::ImageConfig),
    ("CapacityProviderConfig", Builder::CapacityProviderConfig),
];
const LAMBDA_LAYER_VERSION: &[(&str, Builder)] = &[
    ("LayerName", E("layer_name")),
    ("CompatibleRuntimes", E("compatible_runtimes")),
    ("CompatibleArchitectures", E("compatible_architectures")),
    ("Content", Builder::Code),
];
const API_GATEWAY_REST_API: &[(&str, Builder)] = &[
    ("Name", E("name")),
    ("Body", Builder::JsonBody),
    ("Parameters", E("parameters")),
    ("BinaryMediaTypes", E("binary_media_types")),
];
const API_GATEWAY_STAGE: &[(&str, Builder)] = &[
    ("RestApiId", E("rest_api_id")),
    ("StageName", E("stage_name")),
    ("Variables", E("variables")),
];
const API_GATEWAY_RESOURCE: &[(&str, Builder)] = &[
    ("RestApiId", E("rest_api_id")),
    ("ParentId", E("parent_id")),
    ("PathPart", E("path_part")),
];
const API_GATEWAY_METHOD: &[(&str, Builder)] = &[
    ("RestApiId", E("rest_api_id")),
    ("ResourceId", E("resource_id")),
    ("HttpMethod", E("http_method")),
    ("OperationName", E("operation_name")),
    ("AuthorizerId", E("authorizer_id")),
    ("AuthorizationType", E("authorization")),
];
const API_GATEWAY_INTEGRATION: &[(&str, Builder)] = &[
    ("RestApiId", E("rest_api_id")),
    ("ResourceId", E("resource_id")),
    ("HttpMethod", E("http_method")),
    ("Uri", E("uri")),
    ("Type", E("type")),
    ("ContentHandling", E("content_handling")),
    ("ConnectionType", E("connection_type")),
];
const API_GATEWAY_AUTHORIZER: &[(&str, Builder)] = &[
    ("Name", E("name")),
    ("RestApiId", E("rest_api_id")),
    ("AuthorizerUri", E("authorizer_uri")),
    ("IdentitySource", E("identity_source")),
    ("Type", E("type")),
    (
        "IdentityValidationExpression",
        E("identity_validation_expression"),
    ),
];
const API_GATEWAY_INTEGRATION_RESPONSE: &[(&str, Builder)] = &[
    ("RestApiId", E("rest_api_id")),
    ("ResourceId", E("resource_id")),
    ("HttpMethod", E("http_method")),
    ("ResponseParameters", E("response_parameters")),
];
const API_GATEWAY_V2_API: &[(&str, Builder)] = &[
    ("Name", E("name")),
    ("Body", Builder::JsonBody),
    ("Target", E("target")),
    ("ProtocolType", E("protocol_type")),
    ("RouteKey", E("route_key")),
    ("CorsConfiguration", Builder::CorsV2),
];
const API_GATEWAY_V2_ROUTE: &[(&str, Builder)] = &[
    ("ApiId", E("api_id")),
    ("RouteKey", E("route_key")),
    ("Target", E("target")),
    ("OperationName", E("operation_name")),
];
const API_GATEWAY_V2_STAGE: &[(&str, Builder)] = &[
    ("ApiId", E("api_id")),
    ("StageName", E("name")),
    ("StageVariables", E("stage_variables")),
];
const API_GATEWAY_V2_INTEGRATION: &[(&str, Builder)] = &[
    ("ApiId", E("api_id")),
    ("IntegrationType", E("integration_type")),
    ("IntegrationMethod", E("integration_method")),
    ("IntegrationUri", E("integration_uri")),
    ("PayloadFormatVersion", E("payload_format_version")),
];
const API_GATEWAY_V2_AUTHORIZER: &[(&str, Builder)] = &[
    ("ApiId", E("api_id")),
    ("AuthorizerType", E("authorizer_type")),
    ("AuthorizerUri", E("authorizer_uri")),
    ("Name", E("name")),
    (
        "AuthorizerPayloadFormatVersion",
        E("authorizer_payload_format_version"),
    ),
    ("IdentitySource", E("identity_sources")),
    ("EnableSimpleResponses", E("enable_simple_responses")),
];

/// `RESOURCE_TRANSLATOR_MAPPING[tf_type]`.
pub fn resource_translator(tf_type: &str) -> Option<ResourceTranslator> {
    let (cfn_name, property_builder_mapping) = match tf_type {
        TF_AWS_LAMBDA_FUNCTION => (CFN_AWS_LAMBDA_FUNCTION, LAMBDA_FUNCTION),
        TF_AWS_LAMBDA_LAYER_VERSION => (CFN_AWS_LAMBDA_LAYER_VERSION, LAMBDA_LAYER_VERSION),
        TF_AWS_API_GATEWAY_REST_API => (CFN_AWS_APIGATEWAY_RESTAPI, API_GATEWAY_REST_API),
        TF_AWS_API_GATEWAY_STAGE => (CFN_AWS_APIGATEWAY_STAGE, API_GATEWAY_STAGE),
        TF_AWS_API_GATEWAY_RESOURCE => (CFN_AWS_APIGATEWAY_RESOURCE, API_GATEWAY_RESOURCE),
        TF_AWS_API_GATEWAY_METHOD => (CFN_AWS_APIGATEWAY_METHOD, API_GATEWAY_METHOD),
        TF_AWS_API_GATEWAY_INTEGRATION => {
            (INTERNAL_API_GATEWAY_INTEGRATION, API_GATEWAY_INTEGRATION)
        }
        TF_AWS_API_GATEWAY_AUTHORIZER => (CFN_AWS_APIGATEWAY_AUTHORIZER, API_GATEWAY_AUTHORIZER),
        TF_AWS_API_GATEWAY_INTEGRATION_RESPONSE => (
            INTERNAL_API_GATEWAY_INTEGRATION_RESPONSE,
            API_GATEWAY_INTEGRATION_RESPONSE,
        ),
        TF_AWS_API_GATEWAY_V2_API => (CFN_AWS_APIGATEWAY_V2_API, API_GATEWAY_V2_API),
        TF_AWS_API_GATEWAY_V2_ROUTE => (CFN_AWS_APIGATEWAY_V2_ROUTE, API_GATEWAY_V2_ROUTE),
        TF_AWS_API_GATEWAY_V2_STAGE => (CFN_AWS_APIGATEWAY_V2_STAGE, API_GATEWAY_V2_STAGE),
        TF_AWS_API_GATEWAY_V2_INTEGRATION => (
            CFN_AWS_APIGATEWAY_V2_INTEGRATION,
            API_GATEWAY_V2_INTEGRATION,
        ),
        TF_AWS_API_GATEWAY_V2_AUTHORIZER => {
            (CFN_AWS_APIGATEWAY_V2_AUTHORIZER, API_GATEWAY_V2_AUTHORIZER)
        }
        _ => return None,
    };
    Some(ResourceTranslator {
        cfn_name,
        property_builder_mapping,
    })
}

/// What one property builder produced: the CFN value (`None` = not set) and, for code
/// properties, the configuration values of unknown S3 attributes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Built {
    pub value: Option<Value>,
    pub code_config: CodeConfigValues,
}

impl Built {
    fn of(value: Option<Value>) -> Self {
        Built {
            value,
            code_config: IndexMap::new(),
        }
    }
}

/// Runs a property builder over a planned `values` object.
pub fn build(
    builder: Builder,
    tf_properties: &Map<String, Value>,
    resource: &TfResource,
    arena: &ModuleArena,
) -> Result<Built> {
    match builder {
        Builder::Extract(name) => Ok(Built::of(
            tf_properties.get(name).filter(|v| !v.is_null()).cloned(),
        )),
        Builder::Code => build_code_property(tf_properties, resource, arena),
        Builder::Environment => Ok(Built::of(build_lambda_function_environment_property(
            tf_properties,
        ))),
        Builder::ImageConfig => {
            build_lambda_function_image_config_property(tf_properties).map(Built::of)
        }
        Builder::CapacityProviderConfig => Ok(Built::of(build_capacity_provider_config_property(
            tf_properties,
        ))),
        Builder::JsonBody => Ok(Built::of(get_json_body(tf_properties))),
        Builder::CorsV2 => Ok(Built::of(get_cors_v2_api(tf_properties))),
    }
}

/// Python truthiness of `prop_builder(config_resource.attributes, config_resource)` in
/// `_check_unresolvable_values`. The attributes are `ConstantValue`/`References` objects
/// (always truthy) and never block (list) attributes, so: extractors and `_get_json_body`
/// return the attribute object, `_build_code_property` returns the attribute or a non-empty
/// dict when any code attribute exists, and the block-based builders return `None`.
pub fn config_value_truthy(builder: Builder, resource: &TfResource) -> bool {
    let has = |k: &str| resource.attributes.contains_key(k);
    match builder {
        Builder::Extract(name) => has(name),
        Builder::JsonBody => has("body"),
        Builder::Code => [
            "filename",
            "s3_bucket",
            "s3_key",
            "image_uri",
            "s3_object_version",
        ]
        .iter()
        .any(|k| has(k)),
        Builder::Environment
        | Builder::ImageConfig
        | Builder::CapacityProviderConfig
        | Builder::CorsV2 => false,
    }
}

/// `_build_code_property`.
fn build_code_property(
    tf_properties: &Map<String, Value>,
    resource: &TfResource,
    arena: &ModuleArena,
) -> Result<Built> {
    if let Some(filename) = tf_properties.get("filename").filter(|v| truthy(v)) {
        return Ok(Built::of(Some(filename.clone())));
    }
    let mut code = Map::new();
    let mut code_config = IndexMap::new();
    for (tf_name, cfn_name) in [
        ("s3_bucket", "S3Bucket"),
        ("s3_key", "S3Key"),
        ("image_uri", "ImageUri"),
        ("s3_object_version", "S3ObjectVersion"),
    ] {
        if let Some(v) = tf_properties.get(tf_name).filter(|v| !v.is_null()) {
            code.insert(cfn_name.to_string(), v.clone());
        }
    }
    // tf_properties.get("package_type", ZIP): a present null is None, matching neither type.
    let package_type = match tf_properties.get("package_type") {
        None => Some(ZIP),
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => None,
    };
    if package_type == Some(ZIP)
        && (!code.contains_key("S3Bucket")
            || !code.contains_key("S3Key")
            || !code.contains_key("S3ObjectVersion"))
    {
        let bucket = resolve_resource_attribute(arena, resource, "s3_bucket")?;
        let key = resolve_resource_attribute(arena, resource, "s3_key")?;
        let version = resolve_resource_attribute(arena, resource, "s3_object_version")?;
        for (cfn_name, config) in [
            ("S3Bucket", bucket),
            ("S3Key", key),
            ("S3ObjectVersion", version),
        ] {
            if !code.contains_key(cfn_name) && !config.is_empty() {
                code.insert(cfn_name.to_string(), json!(REMOTE_DUMMY_VALUE));
                code_config.insert(format!("{cfn_name}_config_value"), config);
            }
        }
    }
    if package_type == Some(IMAGE) && !code.contains_key("ImageUri") {
        let image_uri = resolve_resource_attribute(arena, resource, "image_uri")?;
        if !image_uri.is_empty() {
            code.insert("ImageUri".into(), json!(REMOTE_DUMMY_VALUE));
        }
    }
    Ok(Built {
        value: Some(Value::Object(code)),
        code_config,
    })
}

/// `_build_lambda_function_environment_property`.
fn build_lambda_function_environment_property(tf_properties: &Map<String, Value>) -> Option<Value> {
    let environment = tf_properties.get("environment").filter(|v| truthy(v))?;
    for env in environment.as_array()? {
        if let Some(variables) = env.get("variables").filter(|v| truthy(v)) {
            return Some(json!({ "Variables": variables }));
        }
    }
    None
}

/// `_build_lambda_function_image_config_property` (with `_check_image_config_value`).
fn build_lambda_function_image_config_property(
    tf_properties: &Map<String, Value>,
) -> Result<Option<Value>> {
    let Some(image_config) = tf_properties.get("image_config").filter(|v| truthy(v)) else {
        return Ok(None);
    };
    let Value::Array(items) = image_config else {
        return Err(PrepareError::Prepare(format!(
            "AWS SAM CLI expects that the value of image_config of aws_lambda_function resource in \
             the terraform plan output to be of type list instead of {}",
            type_repr(image_config)
        )));
    };
    if items.len() > 1 {
        return Err(PrepareError::Prepare(format!(
            "AWS SAM CLI expects that there is only one item in the  image_config property of \
             aws_lambda_function resource in the terraform plan output, but there are \
             {} items",
            items.len()
        )));
    }
    let first = &items[0];
    let mut cfn = Map::new();
    for (tf_name, cfn_name) in [
        ("command", "Command"),
        ("entry_point", "EntryPoint"),
        ("working_directory", "WorkingDirectory"),
    ] {
        if let Some(v) = first.get(tf_name).filter(|v| !v.is_null()) {
            cfn.insert(cfn_name.to_string(), v.clone());
        }
    }
    Ok(Some(Value::Object(cfn)))
}

/// `_build_capacity_provider_config_property`.
fn build_capacity_provider_config_property(tf_properties: &Map<String, Value>) -> Option<Value> {
    let config = tf_properties
        .get("capacity_provider_config")
        .filter(|v| truthy(v))?;
    let block = config.get(0).filter(|v| truthy(v))?;
    let lmi = block
        .get("lambda_managed_instances_capacity_provider_config")
        .filter(|v| truthy(v))?;
    let lmi_block = lmi.get(0).filter(|v| truthy(v))?.as_object()?;
    let mut cfn = Map::new();
    cfn.insert(
        "CapacityProviderArn".into(),
        lmi_block
            .get("capacity_provider_arn")
            .cloned()
            .unwrap_or_else(|| json!("")),
    );
    for (cfn_key, tf_key) in [
        (
            "PerExecutionEnvironmentMaxConcurrency",
            "per_execution_environment_max_concurrency",
        ),
        (
            "ExecutionEnvironmentMemoryGiBPerVCpu",
            "execution_environment_memory_gib_per_vcpu",
        ),
    ] {
        if let Some(v) = lmi_block.get(tf_key) {
            cfn.insert(cfn_key.into(), v.clone());
        }
    }
    Some(json!({ "LambdaManagedInstancesCapacityProviderConfig": cfn }))
}

/// `_get_json_body`: a JSON-string body is decoded, anything else returned as is.
fn get_json_body(tf_properties: &Map<String, Value>) -> Option<Value> {
    let body = tf_properties.get("body");
    if let Some(Value::String(s)) = body {
        if let Ok(v) = serde_json::from_str::<Value>(s) {
            return Some(v).filter(|v| !v.is_null());
        }
    }
    tracing::debug!(
        "Failed to load JSON body for API Gateway body, returning original value: '{}'",
        crate::pyfmt::str_opt(body)
    );
    body.filter(|v| !v.is_null()).cloned()
}

/// `_get_cors_v2_api`.
fn get_cors_v2_api(tf_properties: &Map<String, Value>) -> Option<Value> {
    let cors = tf_properties
        .get("cors_configuration")
        .filter(|v| truthy(v))?;
    let configs = cors.get(0)?;
    let mut out = Map::new();
    for (cfn, tf) in [
        ("AllowCredentials", "allow_credentials"),
        ("AllowHeaders", "allow_headers"),
        ("AllowMethods", "allow_methods"),
        ("AllowOrigins", "allow_origins"),
        ("ExposeHeaders", "expose_headers"),
        ("MaxAge", "max_age"),
    ] {
        if truthy_opt(configs.get(tf)) {
            out.insert(cfn.into(), configs[tf].clone());
        }
    }
    Some(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Expression;

    fn resource(attrs: &[(&str, Expression)]) -> (TfResource, ModuleArena) {
        let mut arena = ModuleArena::default();
        arena.modules.push(Default::default());
        let r = TfResource {
            address: "aws_lambda_function.f".into(),
            resource_type: "aws_lambda_function".into(),
            module: 0,
            attributes: attrs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
            module_full_address: None,
        };
        (r, arena)
    }

    fn props(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    // test_property_builder.py::test_build_code_property_*
    #[test]
    fn code_property() {
        let (r, a) = resource(&[]);
        let b = build(
            Builder::Code,
            &props(json!({"filename": "file.zip"})),
            &r,
            &a,
        )
        .unwrap();
        assert_eq!(b.value, Some(json!("file.zip")));
        let b = build(
            Builder::Code,
            &props(json!({"s3_bucket": "b", "s3_key": "k", "s3_object_version": "1"})),
            &r,
            &a,
        )
        .unwrap();
        assert_eq!(
            b.value,
            Some(json!({"S3Bucket": "b", "S3Key": "k", "S3ObjectVersion": "1"}))
        );
        let b = build(
            Builder::Code,
            &props(json!({"image_uri": "uri", "package_type": "Image"})),
            &r,
            &a,
        )
        .unwrap();
        assert_eq!(b.value, Some(json!({"ImageUri": "uri"})));
    }

    #[test]
    fn code_property_unknown_s3_values() {
        let (r, a) = resource(&[
            (
                "s3_bucket",
                Expression::References(vec!["aws_s3_bucket.b.id".into(), "aws_s3_bucket.b".into()]),
            ),
            ("s3_key", Expression::Constant(json!("key"))),
        ]);
        let b = build(Builder::Code, &props(json!({"s3_key": "key"})), &r, &a).unwrap();
        assert_eq!(
            b.value,
            Some(json!({"S3Key": "key", "S3Bucket": REMOTE_DUMMY_VALUE}))
        );
        assert_eq!(
            b.code_config.get("S3Bucket_config_value"),
            Some(&vec![Resolved::Reference {
                value: "aws_s3_bucket.b.id".into(),
                module_address: None
            }])
        );
        let (r, a) = resource(&[(
            "image_uri",
            Expression::References(vec!["aws_ecr_repository.r.url".into()]),
        )]);
        let b = build(
            Builder::Code,
            &props(json!({"package_type": "Image"})),
            &r,
            &a,
        )
        .unwrap();
        assert_eq!(b.value, Some(json!({"ImageUri": REMOTE_DUMMY_VALUE})));
    }

    #[test]
    fn environment_and_image_config() {
        let p = props(json!({"environment": [{"variables": {"a": "b"}}]}));
        assert_eq!(
            build_lambda_function_environment_property(&p),
            Some(json!({"Variables": {"a": "b"}}))
        );
        assert_eq!(
            build_lambda_function_environment_property(&props(json!({"environment": []}))),
            None
        );
        let p = props(
            json!({"image_config": [{"command": ["c"], "entry_point": null, "working_directory": "/w"}]}),
        );
        assert_eq!(
            build_lambda_function_image_config_property(&p).unwrap(),
            Some(json!({"Command": ["c"], "WorkingDirectory": "/w"}))
        );
        let err = build_lambda_function_image_config_property(&props(
            json!({"image_config": {"command": "x"}}),
        ))
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "AWS SAM CLI expects that the value of image_config of aws_lambda_function resource in the \
             terraform plan output to be of type list instead of <class 'dict'>"
        );
        let err =
            build_lambda_function_image_config_property(&props(json!({"image_config": [{}, {}]})))
                .unwrap_err();
        assert!(err.to_string().ends_with("but there are 2 items"));
    }

    #[test]
    fn json_body_and_cors() {
        assert_eq!(
            get_json_body(&props(json!({"body": "{\"a\": 1}"}))),
            Some(json!({"a": 1}))
        );
        assert_eq!(
            get_json_body(&props(json!({"body": "not json"}))),
            Some(json!("not json"))
        );
        assert_eq!(get_json_body(&props(json!({}))), None);
        assert_eq!(
            get_cors_v2_api(&props(json!({"cors_configuration": [{
                "allow_credentials": true, "allow_headers": ["h"], "allow_methods": [],
                "allow_origins": ["o"], "expose_headers": null, "max_age": 500
            }]}))),
            Some(
                json!({"AllowCredentials": true, "AllowHeaders": ["h"], "AllowOrigins": ["o"], "MaxAge": 500})
            )
        );
    }

    #[test]
    fn capacity_provider_config() {
        let p = props(json!({"capacity_provider_config": [{
            "lambda_managed_instances_capacity_provider_config": [{
                "capacity_provider_arn": "arn", "per_execution_environment_max_concurrency": 10
            }]
        }]}));
        assert_eq!(
            build_capacity_provider_config_property(&p),
            Some(json!({"LambdaManagedInstancesCapacityProviderConfig": {
                "CapacityProviderArn": "arn", "PerExecutionEnvironmentMaxConcurrency": 10
            }}))
        );
    }
}
