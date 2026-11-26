//! `samcli/commands/deploy/auth_utils.py`: which functions expose an Api/HttpApi event or a
//! Function URL without authentication. Read over the stacks' resolved templates
//! (`SamBaseProvider.get_resolved_template_dict`: the translator's
//! `before_transform_template` plugins, so implicit APIs and `Globals` are applied, then
//! intrinsics with the stack's parameters), as `SamFunctionProvider` sees them.
//!
//! shortcut: `DefinitionUri` OpenAPI files are not read (`SwaggerReader`); only an inline
//! `DefinitionBody`'s `security` counts. Upgrade when the swagger reader is ported.

use serde_json::{Map, Value};

use crate::providers::{parameter_values, Stack};
use crate::{intrinsics, LocalError};

/// `auth_per_resource(stacks)`: `(name, has_auth)` per Api/HttpApi event and per
/// Function URL, stack by stack, functions in template order.
pub fn auth_per_resource(stacks: &[Stack]) -> Result<Vec<(String, bool)>, LocalError> {
    let mut out = Vec::new();
    for stack in stacks {
        let resolved = resolved_template(stack)?;
        if let Some(r) = resolved.get("Resources").and_then(Value::as_object) {
            out.extend(auth_per_resources(r));
        }
    }
    Ok(out)
}

/// `SamBaseProvider.get_resolved_template_dict` for one stack.
fn resolved_template(stack: &Stack) -> Result<Value, LocalError> {
    let params = parameter_values(&stack.template, &stack.parameters);
    let mut t = stack.template.clone();
    let mut api = sam_translator::resources::api_state::State::default();
    sam_translator::plugins::before_transform_template(&mut t, &params, &mut api).map_err(|e| {
        use sam_translator::error::{Error, InvalidDocument};
        // `InvalidSamDocumentException`: the document message, then each cause.
        LocalError::User(match e {
            Error::Document(d) => d.joined_message(),
            Error::Cause(c) => InvalidDocument::new(vec![c]).joined_message(),
            Error::NotImplemented(m) => m,
        })
    })?;
    Ok(intrinsics::resolve_template(&t, &params, true))
}

/// The per-stack part of `auth_per_resource` over already-resolved `Resources`.
pub fn auth_per_resources(resources: &Map<String, Value>) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    for (name, r) in resources {
        if r.get("Type").and_then(Value::as_str) != Some("AWS::Serverless::Function") {
            continue;
        }
        let props = r.get("Properties").and_then(Value::as_object);
        if let Some(events) = props
            .and_then(|p| p.get("Events"))
            .and_then(Value::as_object)
        {
            for ev in events.values() {
                for (ty, id) in [("Api", "RestApiId"), ("HttpApi", "ApiId")] {
                    if ev.get("Type").and_then(Value::as_str) != Some(ty) {
                        continue;
                    }
                    let ep = ev.get("Properties");
                    let has = ep.and_then(|p| p.get("Auth")).is_some_and(truthy)
                        || ep
                            .and_then(|p| p.get(id))
                            .is_some_and(|api| api_has_auth(resources, api));
                    out.push((name.clone(), has));
                }
            }
        }
        if let Some(url) = props
            .and_then(|p| p.get("FunctionUrlConfig"))
            .filter(|u| truthy(u))
        {
            let auth = url.get("AuthType").and_then(Value::as_str);
            out.push((format!("{name} Function Url"), auth != Some("NONE")));
        }
    }
    out
}

/// Python truthiness.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `_auth_id`.
fn api_has_auth(resources: &Map<String, Value>, api: &Value) -> bool {
    let name = match api {
        Value::String(s) => s.as_str(),
        Value::Object(m) => m.get("Ref").and_then(Value::as_str).unwrap_or(""),
        _ => "",
    };
    let Some(r) = resources.get(name) else {
        return false;
    };
    let ty = r.get("Type").and_then(Value::as_str).unwrap_or("");
    if ty == "AWS::ApiGateway::RestApi" || ty == "AWS::ApiGatewayV2::Api" {
        return true;
    }
    let props = r.get("Properties");
    if props.and_then(|p| p.get("Auth")).is_some_and(truthy) {
        return true;
    }
    // `_auth_definition_body_and_uri` over an inline body.
    let body = props
        .and_then(|p| p.get("DefinitionBody"))
        .and_then(Value::as_object);
    body.is_some_and(|b| {
        b.get("security").is_some_and(truthy)
            || b.get("paths")
                .and_then(Value::as_object)
                .is_some_and(|paths| {
                    paths.values().filter_map(Value::as_object).any(|verbs| {
                        verbs
                            .values()
                            .filter_map(Value::as_object)
                            .any(|op| op.get("security").is_some_and(truthy))
                    })
                })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn stack(template: Value) -> Stack {
        Stack {
            parent_stack_path: String::new(),
            name: String::new(),
            location: "template.yaml".into(),
            parameters: Map::new(),
            template,
            original_template: None,
            metadata: Map::new(),
        }
    }

    #[test]
    fn auth_detection() {
        let t = json!({"Resources": {
            "F": {"Type": "AWS::Serverless::Function", "Properties": {"Events": {
                "E": {"Type": "Api", "Properties": {"Path": "/", "Method": "get"}}
            }, "FunctionUrlConfig": {"AuthType": "AWS_IAM"}}},
            "G": {"Type": "AWS::Serverless::Function", "Properties": {"Events": {
                "E": {"Type": "Api", "Properties": {"RestApiId": {"Ref": "Api"}}}
            }}},
            "Api": {"Type": "AWS::Serverless::Api", "Properties": {"Auth": {"DefaultAuthorizer": "X"}}}
        }});
        assert_eq!(
            auth_per_resources(t["Resources"].as_object().unwrap()),
            [
                ("F".to_string(), false),
                ("F Function Url".to_string(), true),
                ("G".to_string(), true)
            ]
        );
    }

    /// Review r8 H2: `Globals.Function.FunctionUrlConfig` reaches the function.
    #[test]
    fn globals_function_url_without_auth() {
        let t = json!({
            "Transform": "AWS::Serverless-2016-10-31",
            "Globals": {"Function": {"FunctionUrlConfig": {"AuthType": "NONE"}}},
            "Resources": {"HelloFunction": {"Type": "AWS::Serverless::Function", "Properties": {
                "CodeUri": "hello/", "Handler": "app.handler", "Runtime": "python3.12"}}}
        });
        assert_eq!(
            auth_per_resource(&[stack(t)]).unwrap(),
            [("HelloFunction Function Url".to_string(), false)]
        );
    }

    /// Review r8 H2 (reverse): `Globals.Api.Auth` reaches the implicit API, so the event
    /// counts as authenticated.
    #[test]
    fn globals_api_auth_on_implicit_api() {
        let t = json!({
            "Transform": "AWS::Serverless-2016-10-31",
            "Globals": {"Api": {"Auth": {"DefaultAuthorizer": "AWS_IAM"}}},
            "Resources": {"HelloFunction": {"Type": "AWS::Serverless::Function", "Properties": {
                "CodeUri": "hello/", "Handler": "app.handler", "Runtime": "python3.12",
                "Events": {"Hello": {"Type": "Api", "Properties": {"Path": "/", "Method": "get"}}}}}}
        });
        assert_eq!(
            auth_per_resource(&[stack(t)]).unwrap(),
            [("HelloFunction".to_string(), true)]
        );
    }

    /// The `AuthType` is read after intrinsics are resolved with the parameters.
    #[test]
    fn function_url_auth_type_from_parameter() {
        let t = json!({
            "Transform": "AWS::Serverless-2016-10-31",
            "Parameters": {"Auth": {"Type": "String", "Default": "NONE"}},
            "Resources": {"F": {"Type": "AWS::Serverless::Function", "Properties": {
                "CodeUri": "f/", "Handler": "app.handler", "Runtime": "python3.12",
                "FunctionUrlConfig": {"AuthType": {"Ref": "Auth"}}}}}
        });
        assert_eq!(
            auth_per_resource(&[stack(t)]).unwrap(),
            [("F Function Url".to_string(), false)]
        );
    }
}
