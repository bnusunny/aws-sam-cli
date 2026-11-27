//! `hooks/prepare/resources/apigw.py`: the REST API body validator and folding
//! `aws_api_gateway_integration` / `aws_api_gateway_method_response` into their methods.

use std::collections::BTreeSet;

use indexmap::IndexMap;
use serde_json::{Map, Value};

use crate::error::PrepareError;
use crate::pyfmt::{str_value, truthy, truthy_opt};
use crate::types::{Expression, TfResource};

const INTEGRATION_PROPERTIES: [&str; 4] = ["Uri", "Type", "ContentHandling", "ConnectionType"];

/// `RESTAPITranslationValidator.validate`: an API whose `body` is only known from
/// configuration references (an OpenAPI document built at apply time) is unsupported.
pub fn validate_rest_api(
    resource: &Value,
    config_resource: &TfResource,
) -> Result<(), PrepareError> {
    if unsupported_reference_field("body", resource, config_resource) {
        return Err(PrepareError::openapi_body_not_supported(
            &config_resource.full_address(),
        ));
    }
    Ok(())
}

/// `_unsupported_reference_field`.
fn unsupported_reference_field(
    field: &str,
    resource: &Value,
    config_resource: &TfResource,
) -> bool {
    let planned = truthy_opt(resource.get(field))
        || truthy_opt(resource.get("values").and_then(|v| v.get(field)));
    !planned
        && matches!(
            config_resource.attributes.get(field),
            Some(Expression::References(_))
        )
}

/// `add_integrations_to_methods`.
pub fn add_integrations_to_methods(
    methods: &IndexMap<String, Vec<usize>>,
    integrations: &IndexMap<String, Vec<usize>>,
    cfn: &mut [Value],
) {
    for (config_address, indices) in methods {
        for &i in indices {
            let key = identifier(cfn[i].get("Properties"));
            let Some(props) = find_gateway_integration(&key, integrations, cfn) else {
                tracing::debug!(
                    "A corresponding gateway integration for the gateway method {} was not found",
                    config_address
                );
                continue;
            };
            let mut integration = Map::new();
            for name in INTEGRATION_PROPERTIES {
                if let Some(v) = props.get(name).filter(|v| truthy(v)) {
                    integration.insert(name.to_string(), v.clone());
                }
            }
            if let Some(p) = cfn[i].get_mut("Properties").and_then(Value::as_object_mut) {
                p.insert("Integration".into(), Value::Object(integration));
            }
        }
    }
}

/// `add_integration_responses_to_methods`.
pub fn add_integration_responses_to_methods(
    methods: &IndexMap<String, Vec<usize>>,
    responses: &IndexMap<String, Vec<usize>>,
    cfn: &mut [Value],
) {
    for (config_address, indices) in methods {
        for &i in indices {
            let key = identifier(cfn[i].get("Properties"));
            let Some(props) = find_gateway_integration(&key, responses, cfn) else {
                tracing::debug!(
                    "A corresponding gateway integration response for the gateway method {} was not found",
                    config_address
                );
                continue;
            };
            let response_parameters = props
                .get("ResponseParameters")
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new()));
            let Some(p) = cfn[i].get_mut("Properties").and_then(Value::as_object_mut) else {
                continue;
            };
            let mut integration = match p.get("Integration") {
                Some(Value::Object(m)) => m.clone(),
                _ => Map::new(),
            };
            let mut list = match integration.get("IntegrationResponses") {
                Some(Value::Array(a)) => a.clone(),
                _ => Vec::new(),
            };
            let mut entry = Map::new();
            entry.insert("ResponseParameters".into(), response_parameters);
            list.push(Value::Object(entry));
            integration.insert("IntegrationResponses".into(), Value::Array(list));
            p.insert("Integration".into(), Value::Object(integration));
        }
    }
}

/// `_find_gateway_integration`: a copy of the first integration's properties whose
/// identifier matches.
fn find_gateway_integration(
    key: &BTreeSet<String>,
    integrations: &IndexMap<String, Vec<usize>>,
    cfn: &[Value],
) -> Option<Map<String, Value>> {
    for indices in integrations.values() {
        for &i in indices {
            let props = cfn[i].get("Properties");
            if identifier(props) == *key {
                // The callers' `if not integration_properties`: an empty first match is
                // skipped as if none was found.
                return props
                    .and_then(Value::as_object)
                    .filter(|m| !m.is_empty())
                    .cloned();
            }
        }
    }
    None
}

/// `_gateway_method_integration_identifier`: the *set* {rest api, resource, http method}.
fn identifier(props: Option<&Value>) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    set.insert(reference_from_string_or_intrinsic(props, "RestApiId"));
    set.insert(reference_from_string_or_intrinsic(props, "ResourceId"));
    set.insert(
        props
            .and_then(|p| p.get("HttpMethod"))
            .map_or_else(String::new, str_value),
    );
    set
}

/// `_get_reference_from_string_or_intrinsic`.
fn reference_from_string_or_intrinsic(props: Option<&Value>, key: &str) -> String {
    match props.and_then(|p| p.get(key)) {
        Some(Value::Object(m)) => m.get("Ref").map_or_else(String::new, str_value),
        Some(v) => str_value(v),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Review r10/w4 F7: an integration (or response) whose planned values are all unknown
    /// (`{}`) matches a method with `{}` too, and is skipped, as upstream's falsy check does.
    #[test]
    fn empty_integrations_are_not_folded() {
        let mut cfn = vec![
            json!({"Type": "AWS::ApiGateway::Method", "Properties": {}}),
            json!({"Type": "Internal::ApiGateway::Method::Integration", "Properties": {}}),
            json!({"Type": "Internal::ApiGateway::Method::Integration::Response", "Properties": {}}),
        ];
        let methods: IndexMap<String, Vec<usize>> = [("m".to_string(), vec![0])].into();
        let integrations: IndexMap<String, Vec<usize>> = [("i".to_string(), vec![1])].into();
        let responses: IndexMap<String, Vec<usize>> = [("r".to_string(), vec![2])].into();
        add_integrations_to_methods(&methods, &integrations, &mut cfn);
        add_integration_responses_to_methods(&methods, &responses, &mut cfn);
        assert_eq!(
            cfn[0],
            json!({"Type": "AWS::ApiGateway::Method", "Properties": {}})
        );
    }

    // test_apigw.py::test_add_integrations_to_methods / responses
    #[test]
    fn integrations_fold_into_methods() {
        let mut cfn = vec![
            json!({"Type": "AWS::ApiGateway::Method", "Properties": {
                "RestApiId": {"Ref": "MyRestApi"}, "ResourceId": "abc", "HttpMethod": "POST"}}),
            json!({"Type": "Internal::ApiGateway::Method::Integration", "Properties": {
                "RestApiId": {"Ref": "MyRestApi"}, "ResourceId": "abc", "HttpMethod": "POST",
                "Uri": "my_uri", "Type": "AWS_PROXY", "ContentHandling": ""}}),
            json!({"Type": "Internal::ApiGateway::Method::Integration::Response", "Properties": {
                "RestApiId": {"Ref": "MyRestApi"}, "ResourceId": "abc", "HttpMethod": "POST",
                "ResponseParameters": {"method.response.header.X": true}}}),
        ];
        let methods: IndexMap<String, Vec<usize>> = [("m".to_string(), vec![0])].into();
        let integrations: IndexMap<String, Vec<usize>> = [("i".to_string(), vec![1])].into();
        let responses: IndexMap<String, Vec<usize>> = [("r".to_string(), vec![2])].into();
        add_integrations_to_methods(&methods, &integrations, &mut cfn);
        add_integration_responses_to_methods(&methods, &responses, &mut cfn);
        assert_eq!(
            cfn[0]["Properties"]["Integration"],
            json!({"Uri": "my_uri", "Type": "AWS_PROXY", "IntegrationResponses": [
                {"ResponseParameters": {"method.response.header.X": true}}]})
        );
    }
}
