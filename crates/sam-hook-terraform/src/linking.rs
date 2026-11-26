//! `hooks/prepare/resource_linking.py` and `resources/resource_links.py`: building the
//! configuration module tree, resolving configuration attributes through variables and
//! module outputs, and linking source resources (functions, API Gateway resources) to
//! their destinations (layers, REST APIs, ...).
//!
//! Upstream's twenty-odd `_link_*` functions each build one `ResourceLinkingPair` and run
//! the same `ResourceLinker`; here the pairs are the [`RESOURCE_LINKS`] /
//! [`MULTIPLE_DESTINATIONS_RESOURCE_LINKS`] tables and [`link`] is the linker.

use std::sync::OnceLock;

use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::constants::*;
use crate::error::PrepareError;
use crate::pyfmt::{repr_str, repr_value};
use crate::types::{repr_resolved_list, Expression, ModuleArena, Resolved, TfModule, TfResource};
use crate::utils::{build_cfn_logical_id, get_configuration_address};

type Result<T> = std::result::Result<T, PrepareError>;

const LAMBDA_FUNCTION_RESOURCE_ADDRESS_PREFIX: &str = "aws_lambda_function.";
const LAMBDA_LAYER_RESOURCE_ADDRESS_PREFIX: &str = "aws_lambda_layer_version.";
const API_GATEWAY_REST_API_RESOURCE_ADDRESS_PREFIX: &str = "aws_api_gateway_rest_api.";
const API_GATEWAY_RESOURCE_RESOURCE_ADDRESS_PREFIX: &str = "aws_api_gateway_resource.";
const API_GATEWAY_AUTHORIZER_RESOURCE_ADDRESS_PREFIX: &str = "aws_api_gateway_authorizer.";
const API_GATEWAY_V2_INTEGRATION_RESOURCE_ADDRESS_PREFIX: &str = "aws_apigatewayv2_integration.";
const API_GATEWAY_V2_API_RESOURCE_ADDRESS_PREFIX: &str = "aws_apigatewayv2_api.";
const API_GATEWAY_V2_AUTHORIZER_RESOURCE_ADDRESS_PREFIX: &str = "aws_apigatewayv2_authorizer.";
const TERRAFORM_LOCAL_VARIABLES_ADDRESS_PREFIX: &str = "local.";
const DATA_RESOURCE_ADDRESS_PREFIX: &str = "data.";

/// `apigw.INVOKE_ARN_FORMAT.format(function_logical_id=...)`.
pub(crate) fn invoke_arn(function_logical_id: &str) -> String {
    format!(
        "arn:${{AWS::Partition}}:apigateway:${{AWS::Region}}:lambda:path/2015-03-31/functions/${{{function_logical_id}.Arn}}/invocations"
    )
}

// ---------------------------------------------------------------------------------------
// Module tree (`_build_module` and helpers)
// ---------------------------------------------------------------------------------------

/// `_build_module`: builds the module (and, recursively, its children) into `arena` and
/// returns its index.
pub fn build_module(
    arena: &mut ModuleArena,
    module_name: Option<&str>,
    module_configuration: Option<&Value>,
    input_variables: IndexMap<String, Expression>,
    parent_module_address: Option<&str>,
    parent_module: Option<usize>,
) -> Result<usize> {
    let full_address = build_module_full_address(module_name, parent_module_address);
    tracing::debug!(
        "Parsing module:` {}",
        full_address.as_deref().unwrap_or("root")
    );
    let config = match module_configuration {
        Some(Value::Object(m)) if !m.is_empty() => m,
        _ => {
            return Err(PrepareError::invalid_linking(format!(
                "No module configuration for module: {}",
                full_address.as_deref().unwrap_or("root")
            )))
        }
    };
    let idx = arena.modules.len();
    arena.modules.push(TfModule {
        full_address: full_address.clone(),
        parent_module,
        ..Default::default()
    });

    tracing::debug!("Parsing module variables");
    let variables = build_module_variables_from_configuration(config, input_variables);
    tracing::debug!("Parsing module resources");
    let resources = build_module_resources_from_configuration(config, idx, &full_address);
    tracing::debug!("Parsing module outputs");
    let outputs = build_module_outputs_from_configuration(config);
    {
        let m = &mut arena.modules[idx];
        m.variables = variables;
        m.resources = resources;
        m.outputs = outputs;
    }
    tracing::debug!("Parsing module calls");
    let children = build_child_modules_from_configuration(arena, config, idx, &full_address)?;
    arena.modules[idx].child_modules = children;
    Ok(idx)
}

/// `_build_module_full_address`.
fn build_module_full_address(
    module_name: Option<&str>,
    parent_module_address: Option<&str>,
) -> Option<String> {
    let name = module_name.filter(|n| !n.is_empty())?;
    let mut full = format!("module.{name}");
    if let Some(parent) = parent_module_address.filter(|p| !p.is_empty()) {
        full = format!("{parent}.{full}");
    }
    Some(full)
}

/// `_build_module_variables_from_configuration`.
fn build_module_variables_from_configuration(
    config: &Map<String, Value>,
    input_variables: IndexMap<String, Expression>,
) -> IndexMap<String, Expression> {
    let mut vars = IndexMap::new();
    if let Some(Value::Object(defaults)) = config.get("variables") {
        for (name, value) in defaults {
            let default = value.get("default").cloned().unwrap_or(Value::Null);
            vars.insert(name.clone(), Expression::Constant(default));
        }
    }
    vars.extend(input_variables);
    vars
}

/// `_build_module_resources_from_configuration`.
fn build_module_resources_from_configuration(
    config: &Map<String, Value>,
    module: usize,
    module_full_address: &Option<String>,
) -> IndexMap<String, TfResource> {
    let mut out = IndexMap::new();
    let Some(Value::Array(resources)) = config.get("resources") else {
        return out;
    };
    for config_resource in resources {
        let mut attributes = IndexMap::new();
        if let Some(Value::Object(expressions)) = config_resource.get("expressions") {
            for (name, value) in expressions {
                // upstream does not process block (list-valued) attributes
                if value.is_array() {
                    tracing::debug!(
                        "Skip processing the attribute {} as its value is a map.",
                        name
                    );
                    continue;
                }
                if let Some(expr) = build_expression_from_configuration(value) {
                    attributes.insert(name.clone(), expr);
                }
            }
        }
        let address = config_resource
            .get("address")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let resource_type = config_resource
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        out.insert(
            address.clone(),
            TfResource {
                address,
                resource_type,
                module,
                attributes,
                module_full_address: module_full_address.clone(),
            },
        );
    }
    out
}

/// `_build_module_outputs_from_configuration`.
fn build_module_outputs_from_configuration(
    config: &Map<String, Value>,
) -> IndexMap<String, Expression> {
    let mut out = IndexMap::new();
    if let Some(Value::Object(outputs)) = config.get("outputs") {
        for (name, value) in outputs {
            let empty = Value::Object(Map::new());
            let expression = value.get("expression").unwrap_or(&empty);
            if let Some(expr) = build_expression_from_configuration(expression) {
                out.insert(name.clone(), expr);
            }
        }
    }
    out
}

/// `_build_child_modules_from_configuration`.
fn build_child_modules_from_configuration(
    arena: &mut ModuleArena,
    config: &Map<String, Value>,
    module: usize,
    module_full_address: &Option<String>,
) -> Result<IndexMap<String, usize>> {
    let mut children = IndexMap::new();
    let Some(Value::Object(calls)) = config.get("module_calls") else {
        return Ok(children);
    };
    for (name, call) in calls {
        let mut inputs = IndexMap::new();
        if let Some(Value::Object(expressions)) = call.get("expressions") {
            for (expr_name, value) in expressions {
                if let Some(expr) = build_expression_from_configuration(value) {
                    inputs.insert(expr_name.clone(), expr);
                }
            }
        }
        let child = build_module(
            arena,
            Some(name),
            call.get("module"),
            inputs,
            module_full_address.as_deref(),
            Some(module),
        )?;
        children.insert(name.clone(), child);
    }
    Ok(children)
}

/// `_build_expression_from_configuration`.
fn build_expression_from_configuration(expression: &Value) -> Option<Expression> {
    let constant = expression.get("constant_value").filter(|v| !v.is_null());
    let references = expression.get("references").filter(|v| !v.is_null());
    if let Some(c) = constant {
        return Some(Expression::Constant(c.clone()));
    }
    references.map(|r| {
        Expression::References(
            r.as_array()
                .map(|a| {
                    a.iter()
                        .map(|v| v.as_str().map_or_else(|| repr_value(v), str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
        )
    })
}

// ---------------------------------------------------------------------------------------
// Attribute resolution
// ---------------------------------------------------------------------------------------

/// `_clean_references_list`: drops each reference that is a prefix of the previous one in
/// reverse-sorted order (`a.b[0].arn`, `a.b[0]`, `a.b` -> `a.b[0].arn`).
pub fn clean_references_list(references: &[String]) -> Vec<String> {
    let mut sorted: Vec<&String> = references.iter().collect();
    sorted.sort_by(|a, b| b.cmp(a));
    let mut cleaned: Vec<String> = Vec::new();
    for r in sorted {
        match cleaned.last() {
            Some(last) if last.starts_with(r.as_str()) => {}
            _ => cleaned.push(r.clone()),
        }
    }
    cleaned
}

fn module_output_reference_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^module(?:\.[^\.]+){2}$").expect("static regex"))
}

/// `reference[reference.find(".") + 1 : reference.rfind(".")]` and
/// `reference[reference.rfind(".") + 1 :]`.
fn split_module_reference(reference: &str) -> (String, String) {
    let first = reference.find('.').map_or(0, |i| i + 1);
    let last = reference.rfind('.');
    let name = match last {
        Some(l) if l > first => reference[first..l].to_string(),
        _ => String::new(),
    };
    let output = last.map_or(reference, |l| &reference[l + 1..]).to_string();
    (name, output)
}

/// `_resolve_module_output`.
pub fn resolve_module_output(
    arena: &ModuleArena,
    module: usize,
    output_name: &str,
) -> Result<Vec<Resolved>> {
    let m = arena.get(module);
    let Some(output) = m.outputs.get(output_name) else {
        return Err(PrepareError::invalid_linking(format!(
            "Output {output_name} was not found in module {}",
            m.full_address.as_deref().unwrap_or("None")
        )));
    };
    tracing::debug!(
        "Resolving output {{{}}} for module {{{}}}",
        output_name,
        m.full_address.as_deref().unwrap_or("None")
    );
    let mut results = Vec::new();
    match output {
        Expression::Constant(v) => results.push(Resolved::Constant(v.clone())),
        Expression::References(refs) => {
            for reference in clean_references_list(refs) {
                if reference.starts_with("var.") {
                    let stripped = get_configuration_address(
                        &reference[reference.find('.').map_or(0, |i| i + 1)..],
                    );
                    results.extend(resolve_module_variable(arena, module, &stripped)?);
                } else if reference.starts_with("module.") {
                    if !module_output_reference_re().is_match(&reference) {
                        return Err(PrepareError::invalid_linking(format!(
                            "Module {} contains an invalid reference {reference}",
                            m.full_address.as_deref().unwrap_or("None")
                        )));
                    }
                    let (module_name, child_output) = split_module_reference(&reference);
                    let stripped = get_configuration_address(&module_name);
                    if m.child_modules.is_empty() {
                        return Err(PrepareError::invalid_linking(format!(
                            "Module {} does not have child modules defined",
                            m.full_address.as_deref().unwrap_or("None")
                        )));
                    }
                    let Some(child) = m.child_modules.get(&stripped) else {
                        return Err(PrepareError::invalid_linking(format!(
                            "Module {} does not have {stripped} as a child module",
                            m.full_address.as_deref().unwrap_or("None")
                        )));
                    };
                    results.extend(resolve_module_output(arena, *child, &child_output)?);
                } else {
                    results.push(Resolved::Reference {
                        value: reference,
                        module_address: m.full_address.clone(),
                    });
                }
            }
        }
    }
    Ok(results)
}

/// `_resolve_module_variable`.
pub fn resolve_module_variable(
    arena: &ModuleArena,
    module: usize,
    variable_name: &str,
) -> Result<Vec<Resolved>> {
    let m = arena.get(module);
    tracing::debug!(
        "Resolving module variable for module ({}) and variable ({})",
        m.module_name(),
        variable_name
    );
    let Some(var_value) = m.variables.get(variable_name) else {
        return Err(PrepareError::invalid_linking(format!(
            "The variable {variable_name} could not be found in module {}.",
            m.module_name()
        )));
    };
    let mut results = Vec::new();
    match var_value {
        Expression::Constant(v) => results.push(Resolved::Constant(v.clone())),
        Expression::References(refs) => {
            for reference in clean_references_list(refs) {
                if let Some(rest) = reference.strip_prefix("var.") {
                    let config_var_name = get_configuration_address(rest);
                    if let Some(parent) = m.parent_module {
                        results.extend(resolve_module_variable(arena, parent, &config_var_name)?);
                    }
                } else if reference.starts_with("module.") {
                    let (module_name, output_name) = split_module_reference(&reference);
                    let config_module_name = get_configuration_address(&module_name);
                    let sibling = m
                        .parent_module
                        .and_then(|p| arena.get(p).child_modules.get(&config_module_name));
                    match sibling {
                        Some(child) => {
                            results.extend(resolve_module_output(arena, *child, &output_name)?)
                        }
                        None => {
                            return Err(PrepareError::invalid_linking(format!(
                                "Couldn't find child module {config_module_name}."
                            )))
                        }
                    }
                } else if let Some(parent) = m.parent_module {
                    results.push(Resolved::Reference {
                        value: reference,
                        module_address: arena.get(parent).full_address.clone(),
                    });
                } else {
                    return Err(PrepareError::invalid_linking(
                        "Resource linking entered an invalid state.",
                    ));
                }
            }
        }
    }
    Ok(results)
}

/// `_resolve_resource_attribute`: the constants and resource references an attribute of a
/// configuration resource resolves to.
pub fn resolve_resource_attribute(
    arena: &ModuleArena,
    resource: &TfResource,
    attribute_name: &str,
) -> Result<Vec<Resolved>> {
    tracing::debug!(
        "Resolving resource attribute for resource ({}) and attribute ({})",
        resource.full_address(),
        attribute_name
    );
    let mut results = Vec::new();
    let Some(value) = resource.attributes.get(attribute_name) else {
        tracing::debug!(
            "The value of the attribute {} is None for resource {}",
            attribute_name,
            resource.full_address()
        );
        return Ok(results);
    };
    let refs = match value {
        Expression::Constant(v) => {
            results.push(Resolved::Constant(v.clone()));
            return Ok(results);
        }
        Expression::References(r) => r,
    };
    let module = arena.get(resource.module);
    for reference in clean_references_list(refs) {
        if let Some(rest) = reference.strip_prefix("var.") {
            let config_var_name = get_configuration_address(rest);
            tracing::debug!(
                "Traversing a variable reference: {} to variable named {}",
                reference,
                config_var_name
            );
            results.extend(resolve_module_variable(
                arena,
                resource.module,
                &config_var_name,
            )?);
        } else if reference.starts_with("module.") {
            if !module_output_reference_re().is_match(&reference) {
                tracing::debug!(
                    "Could not traverse the module output reference: {}",
                    reference
                );
                return Err(PrepareError::invalid_linking(format!(
                    "The attribute {attribute_name} in Resource {} has an invalid reference {reference} value",
                    resource.full_address()
                )));
            }
            let (module_name, output_name) = split_module_reference(&reference);
            let config_module_name = get_configuration_address(&module_name);
            let Some(child) = module.child_modules.get(&config_module_name) else {
                return Err(PrepareError::invalid_linking(format!(
                    "The input resource {} does not have a parent module, or we could not find the child module {config_module_name}.",
                    resource.full_address()
                )));
            };
            results.extend(resolve_module_output(arena, *child, &output_name)?);
        } else {
            results.push(Resolved::Reference {
                value: reference,
                module_address: module.full_address.clone(),
            });
        }
    }
    Ok(results)
}

// ---------------------------------------------------------------------------------------
// Resource properties collected while translating (`types.ResourceProperties`)
// ---------------------------------------------------------------------------------------

/// `ResourceProperties`: what translation collected for one Terraform resource type. CFN
/// resources are indices into the translator's resource arena.
#[derive(Debug, Clone, Default)]
pub struct ResourceProperties {
    /// Logical id -> planned-values resource object.
    pub terraform_resources: IndexMap<String, Value>,
    /// Configuration address -> configuration resource.
    pub terraform_config: IndexMap<String, TfResource>,
    /// Configuration address -> translated CFN resources (arena indices).
    pub cfn_resources: IndexMap<String, Vec<usize>>,
}

impl ResourceProperties {
    /// `ResourceProperties.collect`.
    pub fn collect(
        &mut self,
        planned_resource: &Value,
        translated_resource: usize,
        config_resource: &TfResource,
        logical_id: &str,
        resource_full_address: &str,
    ) {
        let config_address = get_configuration_address(resource_full_address);
        self.cfn_resources
            .entry(config_address.clone())
            .or_default()
            .push(translated_resource);
        self.terraform_config
            .insert(config_address, config_resource.clone());
        self.terraform_resources
            .insert(logical_id.to_string(), planned_resource.clone());
    }
}

// ---------------------------------------------------------------------------------------
// The linker (`ResourceLinker`)
// ---------------------------------------------------------------------------------------

/// `ReferenceType`: a resolved link destination.
#[derive(Debug, Clone, PartialEq)]
pub enum DestRef {
    /// `ExistingResourceReference(value)`: a value for a resource outside the project.
    Existing(Value),
    /// `LogicalIdReference(value, resource_type)`: a resource in the project.
    LogicalId {
        value: String,
        resource_type: String,
    },
}

impl DestRef {
    fn repr(&self) -> String {
        match self {
            DestRef::Existing(v) => format!("ExistingResourceReference(value={})", repr_value(v)),
            DestRef::LogicalId {
                value,
                resource_type,
            } => format!(
                "LogicalIdReference(value={}, resource_type={})",
                repr_str(value),
                repr_str(resource_type)
            ),
        }
    }

    /// `{"Ref": id}` for a project resource, else the raw value.
    fn ref_or_value(&self) -> Value {
        match self {
            DestRef::LogicalId { value, .. } => json!({ "Ref": value }),
            DestRef::Existing(v) => v.clone(),
        }
    }
}

fn repr_dest_list(items: &[DestRef]) -> String {
    let parts: Vec<String> = items.iter().map(DestRef::repr).collect();
    format!("[{}]", parts.join(", "))
}

/// The `cfn_resource_update_call_back_function`s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Callback {
    /// `_link_lambda_functions_to_layers_call_back`.
    Layers,
    /// `_link_gateway_resource_to_gateway_rest_apis_rest_api_id_call_back`.
    RestApiId,
    /// `_link_gateway_resource_to_gateway_resource_call_back`.
    GatewayResourceId,
    /// `_link_gateway_resource_to_parent_resource_call_back`.
    ParentId,
    /// `_link_gateway_integration_to_function_call_back`.
    IntegrationUri,
    /// `_link_gateway_authorizer_to_lambda_function_call_back`.
    AuthorizerUri,
    /// `_link_gateway_method_to_gateway_authorizer_call_back`.
    MethodAuthorizerId,
    /// `_link_gateway_v2_route_to_integration_callback`.
    V2RouteTarget,
    /// `_link_gateway_v2_integration_to_lambda_function_callback`.
    V2IntegrationUri,
    /// `_link_gateway_v2_resource_to_api_callback`.
    V2ApiId,
    /// `_link_gateway_v2_api_to_function_callback`.
    V2ApiTarget,
    /// `_link_gateway_v2_route_to_authorizer_callback`.
    V2RouteAuthorizerId,
}

impl Callback {
    /// The `InvalidResourceLinkingException` text for more than one destination, and the
    /// `LOG.info` text for none.
    fn messages(self) -> (&'static str, &'static str) {
        match self {
            Callback::Layers => ("", ""),
            Callback::RestApiId => (
                "Could not link multiple Rest APIs to one Gateway resource",
                "Unable to find any references to Rest APIs, skip linking Gateway resources",
            ),
            Callback::GatewayResourceId => (
                "Could not link multiple Gateway Resources to one Gateway resource",
                "Unable to find any references to the Gateway Resource, skip linking Gateway resources",
            ),
            Callback::ParentId => (
                "Could not link multiple parent Resources to one Gateway resource",
                "Unable to find any references to the parent resource, skip linking Gateway resources",
            ),
            Callback::IntegrationUri => (
                "Could not link multiple Lambda functions to one Gateway integration resource",
                "Unable to find any references to Lambda functions, skip linking Lambda function to Gateway integration",
            ),
            Callback::AuthorizerUri => (
                "Could not link multiple Lambda functions to one Gateway Authorizer",
                "Unable to find any references to Lambda functions, skip linking Lambda function to Gateway Authorizer",
            ),
            Callback::MethodAuthorizerId => (
                "Could not link multiple Lambda Authorizers to one Gateway Method",
                "Unable to find any references to Authorizers, skip linking Gateway Method to Lambda Authorizer",
            ),
            Callback::V2RouteTarget => (
                "Could not link multiple Gateway V2 Integrations to one Gateway V2 Route",
                "Unable to find any references to Gateway V2 Integrations, skip linking Gateway V2 Route to Gateway V2 Integrations",
            ),
            Callback::V2IntegrationUri => (
                "Could not link multiple lambda functions to one Gateway V2 Integration",
                "Unable to find any references to Lambda functions, skip linking Gateway V2 Integration to Lambda Functions",
            ),
            Callback::V2ApiId => (
                "Could not link multiple Gateway V2 Apis to one Gateway V2 resource",
                "Unable to find any references to Gateway V2 APIs, skip linking Gateway V2 resources to Gateway V2 APIs",
            ),
            Callback::V2ApiTarget => (
                "Could not link a V2 API to more than one Lambda Function resources",
                "Unable to find any references to Lambda functions, skip linking Lambda function to Gateway V2 API",
            ),
            Callback::V2RouteAuthorizerId => (
                "Could not link multiple Gateway V2 Authorizers to one Gateway V2 Route",
                "Unable to find any references to Gateway V2 Authorizers, skip linking Gateway V2 Routes to Gateway V2 Authorizers",
            ),
        }
    }

    /// Runs the callback on one CFN resource.
    fn apply(self, cfn_resource: &mut Value, refs: &[DestRef]) -> Result<()> {
        let set = |res: &mut Value, key: &str, v: Value| {
            if let Some(props) = res.get_mut("Properties").and_then(Value::as_object_mut) {
                props.insert(key.to_string(), v);
            }
        };
        if self == Callback::Layers {
            let list: Vec<Value> = refs.iter().map(DestRef::ref_or_value).collect();
            set(cfn_resource, "Layers", Value::Array(list));
            return Ok(());
        }
        let (multiple, none) = self.messages();
        if refs.len() > 1 {
            return Err(PrepareError::invalid_linking(multiple));
        }
        let Some(dest) = refs.first() else {
            tracing::info!("{}", none);
            return Ok(());
        };
        let root_or_ref = |dest: &DestRef| match dest {
            DestRef::LogicalId {
                value,
                resource_type,
            } if resource_type == TF_AWS_API_GATEWAY_REST_API => {
                json!({ "Fn::GetAtt": [value, "RootResourceId"] })
            }
            other => other.ref_or_value(),
        };
        let invoke_sub = |dest: &DestRef| match dest {
            DestRef::LogicalId { value, .. } => json!({ "Fn::Sub": invoke_arn(value) }),
            DestRef::Existing(v) => v.clone(),
        };
        match self {
            Callback::Layers => {}
            Callback::RestApiId => set(cfn_resource, "RestApiId", dest.ref_or_value()),
            Callback::GatewayResourceId => set(cfn_resource, "ResourceId", root_or_ref(dest)),
            Callback::ParentId => set(cfn_resource, "ParentId", root_or_ref(dest)),
            Callback::IntegrationUri => set(cfn_resource, "Uri", invoke_sub(dest)),
            Callback::AuthorizerUri => set(cfn_resource, "AuthorizerUri", invoke_sub(dest)),
            Callback::MethodAuthorizerId | Callback::V2RouteAuthorizerId => {
                set(cfn_resource, "AuthorizerId", dest.ref_or_value())
            }
            Callback::V2RouteTarget => {
                let target = match dest {
                    DestRef::LogicalId { value, .. } => {
                        json!({ "Fn::Join": ["/", ["integrations", { "Ref": value }]] })
                    }
                    DestRef::Existing(Value::String(s)) if !s.starts_with("integrations/") => {
                        Value::String(format!("integrations/{s}"))
                    }
                    DestRef::Existing(v) => v.clone(),
                };
                set(cfn_resource, "Target", target);
            }
            Callback::V2IntegrationUri => {
                let uri = match dest {
                    DestRef::LogicalId { value, .. } => json!({
                        "Fn::Join": [
                            "",
                            [
                                "arn:",
                                {"Ref": "AWS::Partition"},
                                ":apigateway:",
                                {"Ref": "AWS::Region"},
                                ":lambda:path/2015-03-31/functions/",
                                {"Fn::GetAtt": [value, "Arn"]},
                                "/invocations",
                            ],
                        ]
                    }),
                    DestRef::Existing(v) => v.clone(),
                };
                set(cfn_resource, "IntegrationUri", uri);
            }
            Callback::V2ApiId => set(cfn_resource, "ApiId", dest.ref_or_value()),
            Callback::V2ApiTarget => set(cfn_resource, "Target", invoke_sub(dest)),
        }
        Ok(())
    }
}

/// Which configuration resources of the source type take part in a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceFilter {
    All,
    /// `_link_gateway_integrations_to_function_resource`: `type == "AWS_PROXY"` only.
    AwsProxy,
    /// `_link_gateway_v2_api_to_function`: quick-create APIs (with a `target`) only.
    HasTarget,
}

/// One `ResourceLinkingPair` plus the `LinkingPairCaller` that feeds it.
#[derive(Debug, Clone, Copy)]
pub struct LinkSpec {
    pub source: &'static str,
    /// Destination resource types whose planned resources are merged, in order.
    pub destinations: &'static [&'static str],
    /// `expected_destinations`: (resource type prefix, linking attribute).
    pub expected: &'static [(&'static str, &'static str)],
    pub terraform_link_field_name: &'static str,
    pub cfn_link_field_name: &'static str,
    pub callback: Callback,
    pub multiple_exception: &'static str,
    pub local_variable_exception: &'static str,
    /// `_extract_gateway_v2_integration_id_from_route_target_value` instead of identity.
    pub strip_integrations_prefix: bool,
    pub filter: SourceFilter,
}

const fn spec(
    source: &'static str,
    destinations: &'static [&'static str],
    expected: &'static [(&'static str, &'static str)],
    fields: (&'static str, &'static str),
    callback: Callback,
    exceptions: (&'static str, &'static str),
) -> LinkSpec {
    LinkSpec {
        source,
        destinations,
        expected,
        terraform_link_field_name: fields.0,
        cfn_link_field_name: fields.1,
        callback,
        multiple_exception: exceptions.0,
        local_variable_exception: exceptions.1,
        strip_integrations_prefix: false,
        filter: SourceFilter::All,
    }
}

const REST_API_ID: &[(&str, &str)] = &[(API_GATEWAY_REST_API_RESOURCE_ADDRESS_PREFIX, "id")];
const RESOURCE_OR_ROOT: &[(&str, &str)] = &[
    (API_GATEWAY_RESOURCE_RESOURCE_ADDRESS_PREFIX, "id"),
    (
        API_GATEWAY_REST_API_RESOURCE_ADDRESS_PREFIX,
        "root_resource_id",
    ),
];
const FUNCTION_INVOKE_ARN: &[(&str, &str)] =
    &[(LAMBDA_FUNCTION_RESOURCE_ADDRESS_PREFIX, "invoke_arn")];
const V2_API_ID: &[(&str, &str)] = &[(API_GATEWAY_V2_API_RESOURCE_ADDRESS_PREFIX, "id")];

/// `RESOURCE_LINKS`, in upstream order.
pub const RESOURCE_LINKS: &[LinkSpec] = &[
    // _link_lambda_functions_to_layers
    spec(
        TF_AWS_LAMBDA_FUNCTION,
        &[TF_AWS_LAMBDA_LAYER_VERSION],
        &[(LAMBDA_LAYER_RESOURCE_ADDRESS_PREFIX, "arn")],
        ("layers", "Layers"),
        Callback::Layers,
        (
            "OneLambdaLayerLinkingLimitationException",
            "FunctionLayerLocalVariablesLinkingLimitationException",
        ),
    ),
    // _link_gateway_methods_to_gateway_rest_apis
    spec(
        TF_AWS_API_GATEWAY_METHOD,
        &[TF_AWS_API_GATEWAY_REST_API],
        REST_API_ID,
        ("rest_api_id", "RestApiId"),
        Callback::RestApiId,
        (
            "OneRestApiToApiGatewayMethodLinkingLimitationException",
            "RestApiToApiGatewayMethodLocalVariablesLinkingLimitationException",
        ),
    ),
    // _link_gateway_resources_to_gateway_rest_apis
    spec(
        TF_AWS_API_GATEWAY_RESOURCE,
        &[TF_AWS_API_GATEWAY_REST_API],
        REST_API_ID,
        ("rest_api_id", "RestApiId"),
        Callback::RestApiId,
        (
            "OneGatewayResourceToRestApiLinkingLimitationException",
            "GatewayResourceToGatewayRestApiLocalVariablesLinkingLimitationException",
        ),
    ),
    // _link_gateway_stage_to_rest_api
    spec(
        TF_AWS_API_GATEWAY_STAGE,
        &[TF_AWS_API_GATEWAY_REST_API],
        REST_API_ID,
        ("rest_api_id", "RestApiId"),
        Callback::RestApiId,
        (
            "OneRestApiToApiGatewayStageLinkingLimitationException",
            "RestApiToApiGatewayStageLocalVariablesLinkingLimitationException",
        ),
    ),
    // _link_gateway_integrations_to_gateway_rest_apis
    spec(
        TF_AWS_API_GATEWAY_INTEGRATION,
        &[TF_AWS_API_GATEWAY_REST_API],
        REST_API_ID,
        ("rest_api_id", "RestApiId"),
        Callback::RestApiId,
        (
            "OneRestApiToApiGatewayIntegrationLinkingLimitationException",
            "RestApiToApiGatewayIntegrationLocalVariablesLinkingLimitationException",
        ),
    ),
    // _link_gateway_integrations_to_function_resource
    LinkSpec {
        filter: SourceFilter::AwsProxy,
        ..spec(
            TF_AWS_API_GATEWAY_INTEGRATION,
            &[TF_AWS_LAMBDA_FUNCTION],
            FUNCTION_INVOKE_ARN,
            ("uri", "Uri"),
            Callback::IntegrationUri,
            (
                "OneLambdaFunctionResourceToApiGatewayIntegrationLinkingLimitationException",
                "LambdaFunctionToApiGatewayIntegrationLocalVariablesLinkingLimitationException",
            ),
        )
    },
    // _link_gateway_integration_responses_to_gateway_rest_apis
    spec(
        TF_AWS_API_GATEWAY_INTEGRATION_RESPONSE,
        &[TF_AWS_API_GATEWAY_REST_API],
        REST_API_ID,
        ("rest_api_id", "RestApiId"),
        Callback::RestApiId,
        (
            "OneRestApiToApiGatewayIntegrationResponseLinkingLimitationException",
            "RestApiToApiGatewayIntegrationResponseLocalVariablesLinkingLimitationException",
        ),
    ),
    // _link_gateway_authorizer_to_lambda_function
    spec(
        TF_AWS_API_GATEWAY_AUTHORIZER,
        &[TF_AWS_LAMBDA_FUNCTION],
        FUNCTION_INVOKE_ARN,
        ("authorizer_uri", "AuthorizerUri"),
        Callback::AuthorizerUri,
        (
            "OneGatewayAuthorizerToLambdaFunctionLinkingLimitationException",
            "GatewayAuthorizerToLambdaFunctionLocalVariablesLinkingLimitationException",
        ),
    ),
    // _link_gateway_authorizer_to_rest_api
    spec(
        TF_AWS_API_GATEWAY_AUTHORIZER,
        &[TF_AWS_API_GATEWAY_REST_API],
        REST_API_ID,
        ("rest_api_id", "RestApiId"),
        Callback::RestApiId,
        (
            "OneGatewayAuthorizerToRestApiLinkingLimitationException",
            "GatewayAuthorizerToRestApiLocalVariablesLinkingLimitationException",
        ),
    ),
    // _link_gateway_method_to_gateway_authorizer
    spec(
        TF_AWS_API_GATEWAY_METHOD,
        &[TF_AWS_API_GATEWAY_AUTHORIZER],
        &[(API_GATEWAY_AUTHORIZER_RESOURCE_ADDRESS_PREFIX, "id")],
        ("authorizer_id", "AuthorizerId"),
        Callback::MethodAuthorizerId,
        (
            "OneGatewayMethodToGatewayAuthorizerLinkingLimitationException",
            "GatewayMethodToGatewayAuthorizerLocalVariablesLinkingLimitationException",
        ),
    ),
    // _link_gateway_v2_route_to_integration
    LinkSpec {
        strip_integrations_prefix: true,
        ..spec(
            TF_AWS_API_GATEWAY_V2_ROUTE,
            &[TF_AWS_API_GATEWAY_V2_INTEGRATION],
            &[(API_GATEWAY_V2_INTEGRATION_RESOURCE_ADDRESS_PREFIX, "id")],
            ("target", "Target"),
            Callback::V2RouteTarget,
            (
                "OneGatewayV2RouteToGatewayV2IntegrationLinkingLimitationException",
                "GatewayV2RouteToGatewayV2IntegrationLocalVariablesLinkingLimitationException",
            ),
        )
    },
    // _link_gateway_v2_integration_to_lambda_function
    spec(
        TF_AWS_API_GATEWAY_V2_INTEGRATION,
        &[TF_AWS_LAMBDA_FUNCTION],
        FUNCTION_INVOKE_ARN,
        ("integration_uri", "IntegrationUri"),
        Callback::V2IntegrationUri,
        (
            "OneGatewayV2IntegrationToLambdaFunctionLinkingLimitationException",
            "GatewayV2IntegrationToLambdaFunctionLocalVariablesLinkingLimitationException",
        ),
    ),
    // _link_gateway_v2_integration_to_api
    spec(
        TF_AWS_API_GATEWAY_V2_INTEGRATION,
        &[TF_AWS_API_GATEWAY_V2_API],
        V2_API_ID,
        ("api_id", "ApiId"),
        Callback::V2ApiId,
        (
            "OneGatewayV2IntegrationToGatewayV2ApiLinkingLimitationException",
            "GatewayV2IntegrationToGatewayV2ApiLocalVariablesLinkingLimitationException",
        ),
    ),
    // _link_gateway_v2_route_to_api
    spec(
        TF_AWS_API_GATEWAY_V2_ROUTE,
        &[TF_AWS_API_GATEWAY_V2_API],
        V2_API_ID,
        ("api_id", "ApiId"),
        Callback::V2ApiId,
        (
            "OneGatewayV2RouteToGatewayV2ApiLinkingLimitationException",
            "GatewayV2RouteToGatewayV2ApiLocalVariablesLinkingLimitationException",
        ),
    ),
    // _link_gateway_v2_authorizer_to_lambda_function
    spec(
        TF_AWS_API_GATEWAY_V2_AUTHORIZER,
        &[TF_AWS_LAMBDA_FUNCTION],
        FUNCTION_INVOKE_ARN,
        ("authorizer_uri", "AuthorizerUri"),
        Callback::AuthorizerUri,
        (
            "OneGatewayV2AuthorizerToLambdaFunctionLinkingLimitationException",
            "GatewayV2AuthorizerToLambdaFunctionLocalVariablesLinkingLimitationException",
        ),
    ),
    // _link_gateway_v2_authorizer_to_api
    spec(
        TF_AWS_API_GATEWAY_V2_AUTHORIZER,
        &[TF_AWS_API_GATEWAY_V2_API],
        V2_API_ID,
        ("api_id", "ApiId"),
        Callback::V2ApiId,
        (
            "OneGatewayV2AuthorizerToGatewayV2ApiLinkingLimitationException",
            "GatewayV2AuthorizerToGatewayV2ApiLocalVariablesLinkingLimitationException",
        ),
    ),
    // _link_gateway_v2_api_to_function
    LinkSpec {
        filter: SourceFilter::HasTarget,
        ..spec(
            TF_AWS_API_GATEWAY_V2_API,
            &[TF_AWS_LAMBDA_FUNCTION],
            FUNCTION_INVOKE_ARN,
            ("target", "Target"),
            Callback::V2ApiTarget,
            (
                "OneGatewayV2ApiToLambdaFunctionLinkingLimitationException",
                "GatewayV2ApiToLambdaFunctionLocalVariablesLinkingLimitationException",
            ),
        )
    },
    // _link_gateway_v2_stage_to_api
    spec(
        TF_AWS_API_GATEWAY_V2_STAGE,
        &[TF_AWS_API_GATEWAY_V2_API],
        V2_API_ID,
        ("api_id", "ApiId"),
        Callback::V2ApiId,
        (
            "OneGatewayV2StageToGatewayV2ApiLinkingLimitationException",
            "GatewayV2StageToGatewayV2ApiLocalVariablesLinkingLimitationException",
        ),
    ),
    // _link_gateway_v2_route_to_authorizer
    spec(
        TF_AWS_API_GATEWAY_V2_ROUTE,
        &[TF_AWS_API_GATEWAY_V2_AUTHORIZER],
        &[(API_GATEWAY_V2_AUTHORIZER_RESOURCE_ADDRESS_PREFIX, "id")],
        ("authorizer_id", "AuthorizerId"),
        Callback::V2RouteAuthorizerId,
        (
            "OneGatewayV2RouteToGatewayV2AuthorizerLinkingLimitationException",
            "GatewayV2RouteToGatewayV2AuthorizerLocalVariablesLinkingLimitationException",
        ),
    ),
];

/// `MULTIPLE_DESTINATIONS_RESOURCE_LINKS`, in upstream order.
pub const MULTIPLE_DESTINATIONS_RESOURCE_LINKS: &[LinkSpec] = &[
    // _link_gateway_resources_to_parents
    spec(
        TF_AWS_API_GATEWAY_RESOURCE,
        &[TF_AWS_API_GATEWAY_REST_API, TF_AWS_API_GATEWAY_RESOURCE],
        &[
            (API_GATEWAY_REST_API_RESOURCE_ADDRESS_PREFIX, "root_resource_id"),
            (API_GATEWAY_RESOURCE_RESOURCE_ADDRESS_PREFIX, "id"),
        ],
        ("parent_id", "ParentId"),
        Callback::ParentId,
        (
            "OneGatewayResourceToParentResourceLinkingLimitationException",
            "GatewayResourceToParentResourceLocalVariablesLinkingLimitationException",
        ),
    ),
    // _link_gateway_method_to_gateway_resource
    spec(
        TF_AWS_API_GATEWAY_METHOD,
        &[TF_AWS_API_GATEWAY_REST_API, TF_AWS_API_GATEWAY_RESOURCE],
        RESOURCE_OR_ROOT,
        ("resource_id", "ResourceId"),
        Callback::GatewayResourceId,
        (
            "OneGatewayResourceToApiGatewayMethodLinkingLimitationException",
            "GatewayResourceToApiGatewayMethodLocalVariablesLinkingLimitationException",
        ),
    ),
    // _link_gateway_integrations_to_gateway_resource
    spec(
        TF_AWS_API_GATEWAY_INTEGRATION,
        &[TF_AWS_API_GATEWAY_REST_API, TF_AWS_API_GATEWAY_RESOURCE],
        RESOURCE_OR_ROOT,
        ("resource_id", "ResourceId"),
        Callback::GatewayResourceId,
        (
            "OneGatewayResourceToApiGatewayIntegrationLinkingLimitationException",
            "GatewayResourceToApiGatewayIntegrationLocalVariablesLinkingLimitationException",
        ),
    ),
    // _link_gateway_integration_responses_to_gateway_resource
    spec(
        TF_AWS_API_GATEWAY_INTEGRATION_RESPONSE,
        &[TF_AWS_API_GATEWAY_REST_API, TF_AWS_API_GATEWAY_RESOURCE],
        RESOURCE_OR_ROOT,
        ("resource_id", "ResourceId"),
        Callback::GatewayResourceId,
        (
            "OneGatewayResourceToApiGatewayIntegrationResponseLinkingLimitationException",
            "GatewayResourceToApiGatewayIntegrationResponseLocalVariablesLinkingLimitationException",
        ),
    ),
];

/// `ResourceLinker(pair).link_resources()` for one [`LinkSpec`].
pub fn link(
    spec: &LinkSpec,
    arena: &ModuleArena,
    source: &ResourceProperties,
    destinations: &IndexMap<String, Value>,
    cfn: &mut [Value],
) -> Result<()> {
    let linker = Linker {
        spec,
        arena,
        destinations,
    };
    for (config_address, resource) in &source.terraform_config {
        let included = match spec.filter {
            SourceFilter::All => true,
            SourceFilter::AwsProxy => matches!(
                resource.attributes.get("type"),
                Some(Expression::Constant(Value::String(s))) if s == "AWS_PROXY"
            ),
            SourceFilter::HasTarget => resource.attributes.contains_key("target"),
        };
        if !included {
            continue;
        }
        if let Some(indices) = source.cfn_resources.get(config_address) {
            tracing::debug!(
                "Linking destination resource for source resource: {}",
                resource.full_address()
            );
            linker.handle_linking(resource, indices, cfn)?;
        }
    }
    Ok(())
}

struct Linker<'a> {
    spec: &'a LinkSpec,
    arena: &'a ModuleArena,
    destinations: &'a IndexMap<String, Value>,
}

impl Linker<'_> {
    /// `ResourceLinker._handle_linking`: applied instances (with a planned linking field)
    /// link by value, the others through the configuration.
    fn handle_linking(
        &self,
        source: &TfResource,
        indices: &[usize],
        cfn: &mut [Value],
    ) -> Result<()> {
        let mut non_applied = Vec::new();
        let mut applied = Vec::new();
        for &i in indices {
            let field = cfn[i]
                .get("Properties")
                .and_then(|p| p.get(self.spec.cfn_link_field_name))
                .filter(|v| !v.is_null());
            if field.is_none() {
                non_applied.push(i);
            } else {
                applied.push(i);
            }
        }
        for i in applied {
            self.link_using_linking_fields(&mut cfn[i])?;
        }
        self.link_using_terraform_config(source, &non_applied, cfn)
    }

    /// `ResourceLinker._link_using_terraform_config`.
    fn link_using_terraform_config(
        &self,
        source: &TfResource,
        indices: &[usize],
        cfn: &mut [Value],
    ) -> Result<()> {
        if indices.is_empty() {
            tracing::debug!(
                "No matching CFN resources for configuration {}",
                source.full_address()
            );
            return Ok(());
        }
        let resolved =
            resolve_resource_attribute(self.arena, source, self.spec.terraform_link_field_name)?;
        let dest = self.process_resolved_resources(source, &resolved)?;
        if dest.len() > 1 {
            return Err(PrepareError::one_resource_linking(
                self.spec.multiple_exception,
                &repr_dest_list(&dest),
                &source.full_address(),
            ));
        }
        if dest.is_empty() {
            tracing::debug!(
                "There are no destination resources defined for the source resource {}, skipping linking.",
                source.full_address()
            );
            return Ok(());
        }
        for &i in indices {
            self.spec.callback.apply(&mut cfn[i], &dest)?;
        }
        Ok(())
    }

    /// `ResourceLinker._link_using_linking_fields`.
    fn link_using_linking_fields(&self, cfn_resource: &mut Value) -> Result<()> {
        let values = cfn_resource
            .get("Properties")
            .and_then(|p| p.get(self.spec.cfn_link_field_name))
            .cloned()
            .unwrap_or(Value::Null);
        let values: Vec<Value> = match values {
            Value::Array(a) => a,
            other => vec![other],
        };
        let values: Vec<Value> = values
            .into_iter()
            .map(|v| match v {
                Value::String(s) if self.spec.strip_integrations_prefix => Value::String(
                    s.strip_prefix("integrations/")
                        .map_or(s.clone(), str::to_string),
                ),
                other => other,
            })
            .collect();

        let mut expected_map: IndexMap<&str, &str> = IndexMap::new();
        for (prefix, attr) in self.spec.expected {
            expected_map.insert(prefix, attr);
        }
        let mut mapping: IndexMap<String, (String, String)> = IndexMap::new();
        for (logical_id, dest) in self.destinations {
            let dest_type = dest.get("type").and_then(Value::as_str).unwrap_or("");
            let attr = expected_map
                .get(format!("{dest_type}.").as_str())
                .copied()
                .unwrap_or("");
            if let Some(Value::String(v)) = dest.get("values").and_then(|vals| vals.get(attr)) {
                if !v.is_empty() {
                    mapping.insert(v.clone(), (logical_id.clone(), dest_type.to_string()));
                }
            }
        }
        let dest: Vec<DestRef> = values
            .into_iter()
            .map(|v| match v.as_str().and_then(|s| mapping.get(s)) {
                Some((id, ty)) => DestRef::LogicalId {
                    value: id.clone(),
                    resource_type: ty.clone(),
                },
                None => DestRef::Existing(v),
            })
            .collect();
        if dest.is_empty() {
            tracing::debug!("Skipping linking call back, no destination resources discovered.");
            return Ok(());
        }
        self.spec.callback.apply(cfn_resource, &dest)
    }

    /// `ResourceLinker._process_resolved_resources`.
    fn process_resolved_resources(
        &self,
        source: &TfResource,
        resolved: &[Resolved],
    ) -> Result<Vec<DestRef>> {
        let mut dest = Vec::new();
        let mut refers_to_constants = false;
        let mut refers_to_data = false;
        for r in resolved {
            match r {
                Resolved::Constant(_) => refers_to_constants = true,
                Resolved::Reference {
                    value,
                    module_address,
                } => {
                    let processed =
                        self.process_reference_resource_value(source, value, module_address)?;
                    if processed.is_empty() {
                        refers_to_data = true;
                    }
                    dest.extend(processed);
                }
            }
        }
        if (refers_to_constants || refers_to_data) && !dest.is_empty() {
            return Err(PrepareError::one_resource_linking(
                self.spec.multiple_exception,
                &repr_resolved_list(resolved),
                &source.full_address(),
            ));
        }
        Ok(dest)
    }

    /// `ResourceLinker._process_reference_resource_value`.
    fn process_reference_resource_value(
        &self,
        source: &TfResource,
        value: &str,
        module_address: &Option<String>,
    ) -> Result<Vec<DestRef>> {
        if value.starts_with(DATA_RESOURCE_ADDRESS_PREFIX) {
            return Ok(Vec::new());
        }
        if value.starts_with(TERRAFORM_LOCAL_VARIABLES_ADDRESS_PREFIX) {
            return Err(PrepareError::local_variables_linking(
                self.spec.local_variable_exception,
                value,
                &source.full_address(),
            ));
        }
        for (prefix, attr) in self.spec.expected {
            if !value.starts_with(prefix) {
                continue;
            }
            if !value.ends_with(attr) {
                continue;
            }
            let name = py_slice(value, prefix.chars().count(), attr.chars().count() + 1);
            let full_address = match module_address.as_deref().filter(|m| !m.is_empty()) {
                Some(m) => format!("{m}.{prefix}{name}"),
                None => format!("{prefix}{name}"),
            };
            let logical_id = build_cfn_logical_id(&full_address);
            let mut out = Vec::new();
            if let Some(dest) = self.destinations.get(&logical_id) {
                out.push(DestRef::LogicalId {
                    value: logical_id,
                    resource_type: dest
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                });
            }
            return Ok(out);
        }
        let expected: Vec<String> = self
            .spec
            .expected
            .iter()
            .map(|(prefix, attr)| {
                format!("destination resource type {prefix} using {attr} property")
            })
            .collect();
        Err(PrepareError::unexpected_destination(format!(
            "Could not use the value {value} as a destination for the source resource {}. \
             The expected destination resources should be of {}.",
            source.full_address(),
            expected.join(", ")
        )))
    }
}

/// Python `s[start:-end_from_back]` on characters.
fn py_slice(s: &str, start: usize, end_from_back: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    let start = start.min(n);
    let end = n.saturating_sub(end_from_back);
    if end <= start {
        String::new()
    } else {
        chars[start..end].iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_references() {
        let refs: Vec<String> = [
            "aws_lambda_layer_version.layer1[0].arn",
            "aws_lambda_layer_version.layer1[0]",
            "aws_lambda_layer_version.layer1",
            "aws_lambda_layer_version.layer2.arn",
            "aws_lambda_layer_version.layer2",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            clean_references_list(&refs),
            vec![
                "aws_lambda_layer_version.layer2.arn".to_string(),
                "aws_lambda_layer_version.layer1[0].arn".to_string(),
            ]
        );
        assert!(clean_references_list(&[]).is_empty());
    }

    #[test]
    fn py_slice_matches_python() {
        assert_eq!(
            py_slice(
                "aws_lambda_layer_version.layer1.arn",
                "aws_lambda_layer_version.".len(),
                4
            ),
            "layer1"
        );
        assert_eq!(py_slice("ab", 5, 1), "");
    }
}
