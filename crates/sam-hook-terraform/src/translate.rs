//! `hooks/prepare/translate.py`: `terraform show -json` output -> CloudFormation dict.
//!
//! Upstream shares each translated resource dict between `cfn_dict["Resources"]`, the
//! per-type `ResourceProperties` and the code map, and mutates it through any of them.
//! Here translated resources live in [`CfnResources::arena`] and every view holds indices.

use std::collections::HashMap;
use std::collections::VecDeque;

use indexmap::IndexMap;
use md5::{Digest, Md5};
use serde_json::{json, Map, Value};

use crate::apigw;
use crate::constants::*;
use crate::enrich::{self, EnrichContext};
use crate::error::PrepareError;
use crate::linking::{
    self, build_module, resolve_resource_attribute, ResourceProperties,
    MULTIPLE_DESTINATIONS_RESOURCE_LINKS, RESOURCE_LINKS,
};
use crate::property_builder::{self, resource_translator, CodeConfigValues};
use crate::pyfmt::{repr_str, str_value, truthy};
use crate::types::{Expression, ModuleArena, Resolved, SamMetadataResource, TfResource};
use crate::utils::{
    build_cfn_logical_id, calculate_configuration_attribute_value_hash, get_configuration_address,
    get_sam_metadata_planned_resource_value_attribute, HashInput,
};

type Result<T> = std::result::Result<T, PrepareError>;

const SAM_METADATA_RESOURCE_TYPE: &str = "null_resource";
const SAM_METADATA_NAME_PREFIX: &str = "sam_metadata_";
const AWS_PROVIDER_NAME: &str = "registry.terraform.io/hashicorp/aws";
const NULL_RESOURCE_PROVIDER_NAME: &str = "registry.terraform.io/hashicorp/null";

/// The Terraform types that have a `ResourceProperties` (`get_resource_property_mapping`).
const RESOURCE_PROPERTY_TYPES: [&str; 14] = [
    TF_AWS_LAMBDA_LAYER_VERSION,
    TF_AWS_LAMBDA_FUNCTION,
    TF_AWS_API_GATEWAY_RESOURCE,
    TF_AWS_API_GATEWAY_REST_API,
    TF_AWS_API_GATEWAY_METHOD,
    TF_AWS_API_GATEWAY_STAGE,
    TF_AWS_API_GATEWAY_INTEGRATION,
    TF_AWS_API_GATEWAY_INTEGRATION_RESPONSE,
    TF_AWS_API_GATEWAY_AUTHORIZER,
    TF_AWS_API_GATEWAY_V2_ROUTE,
    TF_AWS_API_GATEWAY_V2_INTEGRATION,
    TF_AWS_API_GATEWAY_V2_API,
    TF_AWS_API_GATEWAY_V2_AUTHORIZER,
    TF_AWS_API_GATEWAY_V2_STAGE,
];

/// The translated resources: the arena every view indexes into, and `cfn_dict["Resources"]`.
#[derive(Debug, Default)]
pub struct CfnResources {
    pub arena: Vec<Value>,
    /// Logical id -> arena index, in `cfn_dict["Resources"]` order.
    pub resources: IndexMap<String, usize>,
    /// The `*_config_value` entries of each resource's code dict (see [`CodeConfigValues`]).
    pub code_config: HashMap<usize, CodeConfigValues>,
}

/// `lambda_resources_to_code_map`: code hash -> (arena index, logical id) list.
pub type LambdaCodeMap = IndexMap<String, Vec<(usize, String)>>;

/// Inputs of `translate_to_cfn` besides the plan.
#[derive(Debug, Clone)]
pub struct TranslateContext<'a> {
    pub output_directory_path: &'a str,
    pub terraform_application_dir: &'a str,
    pub project_root_dir: &'a str,
    pub mount_symlinks: bool,
    /// The python command for the Makefile; `None` probes PATH (`_get_python_command_name`).
    pub python_command_name: Option<&'a str>,
}

/// `_get_modules`: breadth-first over (planned module, configuration module); a module's
/// children are queued (and validated) only when iteration resumes after it, as upstream's
/// generator does.
struct ModuleIter<'a> {
    queue: VecDeque<(&'a Value, usize)>,
    pending: Option<(&'a Value, usize)>,
}

impl<'a> ModuleIter<'a> {
    fn new(root: &'a Value, root_module: usize) -> Self {
        ModuleIter {
            queue: VecDeque::from([(root, root_module)]),
            pending: None,
        }
    }

    fn next(&mut self, arena: &ModuleArena) -> Result<Option<(&'a Value, usize)>> {
        if let Some((module, config)) = self.pending.take() {
            add_child_modules_to_queue(module, config, arena, &mut self.queue)?;
        }
        let item = self.queue.pop_front();
        self.pending = item;
        Ok(item)
    }
}

/// `_add_child_modules_to_queue`.
fn add_child_modules_to_queue<'a>(
    module: &'a Value,
    config: usize,
    arena: &ModuleArena,
    queue: &mut VecDeque<(&'a Value, usize)>,
) -> Result<()> {
    let Some(children) = module.get("child_modules").and_then(Value::as_array) else {
        return Ok(());
    };
    for child in children {
        let config_address = child
            .get("address")
            .and_then(Value::as_str)
            .map(get_configuration_address);
        let module_name = config_address
            .as_deref()
            .map(|a| a[a.rfind('.').map_or(0, |i| i + 1)..].to_string());
        let child_config = module_name
            .as_deref()
            .filter(|n| !n.is_empty())
            .and_then(|n| arena.get(config).child_modules.get(n).copied());
        match child_config {
            Some(c) => queue.push_back((child, c)),
            None => {
                return Err(PrepareError::Prepare(format!(
                    "Module {} exists in terraform planned_value, but does not exist in terraform configuration",
                    config_address.as_deref().unwrap_or("None")
                )))
            }
        }
    }
    Ok(())
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// `resource_address` (`type.name`, or `data.type.name` for data sources).
fn resource_address(resource: &Value) -> String {
    let ty = str_field(resource, "type");
    let name = str_field(resource, "name");
    if resource.get("mode").and_then(Value::as_str) == Some("data") {
        format!("data.{ty}.{name}")
    } else {
        format!("{ty}.{name}")
    }
}

fn values_of(resource: &Value) -> Map<String, Value> {
    resource
        .get("values")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// `_check_unresolvable_values`: warns once when a planned property is unknown but its
/// configuration value exists (so `terraform apply` would resolve it).
fn check_unresolvable_values(root: &Value, root_module: usize, arena: &ModuleArena) -> Result<()> {
    let mut modules = ModuleIter::new(root, root_module);
    while let Some((module, config)) = modules.next(arena)? {
        let Some(resources) = module.get("resources").and_then(Value::as_array) else {
            continue;
        };
        for resource in resources {
            let Some(translator) = resource_translator(str_field(resource, "type")) else {
                continue;
            };
            let values = values_of(resource);
            let config_address = get_configuration_address(&resource_address(resource));
            let Some(config_resource) = arena.get(config).resources.get(&config_address) else {
                // upstream: `curr_tf_module.resources[config_resource_address]` -> KeyError
                return Err(PrepareError::unexpected(
                    "KeyError",
                    repr_str(&config_address),
                ));
            };
            for (_, builder) in translator.property_builder_mapping {
                let planned = property_builder::build(*builder, &values, config_resource, arena)?;
                let config_truthy =
                    property_builder::config_value_truthy(*builder, config_resource);
                if config_truthy && !planned.value.as_ref().is_some_and(truthy) {
                    // `Colored().color_log(.., Colors.WARNING)` without rich logging:
                    // `click.style(msg, fg="yellow")`.
                    // tracing escapes ANSI codes, so the coloured line is written directly.
                    eprintln!(
                        "\x1b[33m\nUnresolvable attributes discovered in project, run terraform apply to resolve them.\n\x1b[0m"
                    );
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

/// A source of `_map_s3_sources_to_functions`: the planned `source` (when truthy) and its
/// configuration value otherwise.
#[derive(Debug, Clone)]
struct S3Source {
    planned: Option<Value>,
    config: Vec<Resolved>,
}

/// A planned string or resolved configuration value, as hashed upstream.
#[derive(Debug, Clone)]
enum HashArg {
    Str(String),
    Refs(Vec<Resolved>),
}

impl HashArg {
    fn hash(&self) -> String {
        match self {
            HashArg::Str(s) => calculate_configuration_attribute_value_hash(HashInput::Str(s)),
            HashArg::Refs(r) => {
                calculate_configuration_attribute_value_hash(HashInput::Resolved(r))
            }
        }
    }

    fn truthy(&self) -> bool {
        match self {
            HashArg::Str(s) => !s.is_empty(),
            HashArg::Refs(r) => !r.is_empty(),
        }
    }

    fn from_value(v: &Value) -> Self {
        HashArg::Str(str_value(v))
    }
}

/// `_get_s3_object_hash`.
fn get_s3_object_hash(bucket: &HashArg, key: &HashArg) -> String {
    let mut md5 = Md5::new();
    md5.update(bucket.hash().as_bytes());
    md5.update(key.hash().as_bytes());
    hex::encode(md5.finalize())
}

/// `translate_to_cfn`: translates a `terraform show -json` document into a CloudFormation
/// dict, enriching it with the sam metadata resources and writing the Makefile.
pub fn translate_to_cfn(tf_json: &Value, ctx: &TranslateContext<'_>) -> Result<Value> {
    let mut cfn_dict = Map::new();
    cfn_dict.insert("AWSTemplateFormatVersion".into(), json!("2010-09-09"));
    cfn_dict.insert("Resources".into(), json!({}));
    let root_module = tf_json
        .get("planned_values")
        .and_then(|p| p.get("root_module"))
        .filter(|v| truthy(v));
    let Some(root_module) = root_module else {
        return Ok(Value::Object(cfn_dict));
    };

    tracing::debug!("Mapping Lambda functions to their corresponding layers.");
    let mut input_vars = IndexMap::new();
    if let Some(Value::Object(vars)) = tf_json.get("variables") {
        for (name, value) in vars {
            input_vars.insert(
                name.clone(),
                Expression::Constant(value.get("value").cloned().unwrap_or(Value::Null)),
            );
        }
    }
    let mut arena = ModuleArena::default();
    let root_config = tf_json
        .get("configuration")
        .and_then(|c| c.get("root_module"));
    let root_tf_module = build_module(&mut arena, Some(""), root_config, input_vars, None, None)?;

    let mut s3_hash_to_source: IndexMap<String, S3Source> = IndexMap::new();
    let mut lambda_code_map: LambdaCodeMap = IndexMap::new();
    let mut sam_metadata_resources: Vec<SamMetadataResource> = Vec::new();
    let mut props: IndexMap<&'static str, ResourceProperties> = RESOURCE_PROPERTY_TYPES
        .iter()
        .map(|t| (*t, ResourceProperties::default()))
        .collect();
    let mut cfn = CfnResources::default();

    check_unresolvable_values(root_module, root_tf_module, &arena)?;

    let mut modules = ModuleIter::new(root_module, root_tf_module);
    while let Some((module, config)) = modules.next(&arena)? {
        let module_address = module
            .get("address")
            .and_then(Value::as_str)
            .map(str::to_string);
        let Some(resources) = module.get("resources").and_then(Value::as_array) else {
            continue;
        };
        for resource in resources {
            let provider = str_field(resource, "provider_name");
            let resource_type = str_field(resource, "type");
            let resource_name = str_field(resource, "name");
            let full_address = str_field(resource, "address").to_string();
            let values = values_of(resource);
            let config_address = get_configuration_address(&resource_address(resource));
            let Some(config_resource) = arena.get(config).resources.get(&config_address) else {
                return Err(PrepareError::Prepare(format!(
                    "There is no configuration resource for resource address {full_address} and \
                     configuration address {config_address}"
                )));
            };

            if provider == NULL_RESOURCE_PROVIDER_NAME
                && resource_type == SAM_METADATA_RESOURCE_TYPE
                && resource_name.starts_with(SAM_METADATA_NAME_PREFIX)
            {
                add_metadata_resource_to_metadata_list(
                    SamMetadataResource {
                        current_module_address: module_address.clone(),
                        resource: resource.clone(),
                        config_resource: config_resource.clone(),
                    },
                    &mut sam_metadata_resources,
                );
                continue;
            }
            if provider != AWS_PROVIDER_NAME {
                continue;
            }

            if resource_type == "aws_s3_object" {
                let attr_or_config = |name: &str| -> Result<HashArg> {
                    Ok(match values.get(name) {
                        Some(v) => HashArg::from_value(v),
                        None => HashArg::Refs(resolve_resource_attribute(
                            &arena,
                            config_resource,
                            name,
                        )?),
                    })
                };
                let bucket = attr_or_config("bucket")?;
                let key = attr_or_config("key")?;
                let obj_hash = get_s3_object_hash(&bucket, &key);
                let planned = values.get("source").filter(|v| truthy(v)).cloned();
                let config_source = if planned.is_some() {
                    Vec::new()
                } else {
                    resolve_resource_attribute(&arena, config_resource, "source")?
                };
                s3_hash_to_source.insert(
                    obj_hash,
                    S3Source {
                        planned,
                        config: config_source,
                    },
                );
            }

            let Some(translator) = resource_translator(resource_type) else {
                continue;
            };
            tracing::debug!("Processing resource {}", full_address);
            let mut properties = Map::new();
            let mut code_config = CodeConfigValues::new();
            for (cfn_name, builder) in translator.property_builder_mapping {
                let built = property_builder::build(*builder, &values, config_resource, &arena)?;
                if let Some(v) = built.value {
                    properties.insert(cfn_name.to_string(), v);
                    code_config.extend(built.code_config);
                }
            }
            let mut metadata = Map::new();
            metadata.insert("SamResourceId".into(), json!(full_address));
            if cfn_code_property(translator.cfn_name).is_some() {
                metadata.insert("SkipBuild".into(), json!(true));
            }
            let translated = json!({
                "Type": translator.cfn_name,
                "Properties": properties,
                "Metadata": metadata,
            });
            let logical_id = build_cfn_logical_id(&full_address);
            let idx = cfn.arena.len();
            cfn.arena.push(translated);
            if !code_config.is_empty() {
                cfn.code_config.insert(idx, code_config);
            }
            if !translator.cfn_name.starts_with(INTERNAL_PREFIX) {
                cfn.resources.insert(logical_id.clone(), idx);
            }

            if let Some(p) = props.get_mut(resource_type) {
                p.collect(resource, idx, config_resource, &logical_id, &full_address);
                if resource_type == TF_AWS_LAMBDA_FUNCTION
                    || resource_type == TF_AWS_LAMBDA_LAYER_VERSION
                {
                    add_lambda_resources_to_code_map(
                        resource_type,
                        &cfn.arena[idx],
                        idx,
                        &logical_id,
                        config_resource,
                        &arena,
                        &mut lambda_code_map,
                    )?;
                }
            }
            if resource_type == TF_AWS_API_GATEWAY_REST_API
                || resource_type == TF_AWS_API_GATEWAY_V2_API
            {
                apigw::validate_rest_api(resource, config_resource)?;
            }
        }
    }

    tracing::debug!("Mapping S3 object sources to corresponding functions");
    map_s3_sources_to_functions(&s3_hash_to_source, &mut cfn, &mut lambda_code_map);

    handle_linking(&props, &arena, &mut cfn.arena)?;

    apigw::add_integrations_to_methods(
        &props[TF_AWS_API_GATEWAY_METHOD].cfn_resources,
        &props[TF_AWS_API_GATEWAY_INTEGRATION].cfn_resources,
        &mut cfn.arena,
    );
    apigw::add_integration_responses_to_methods(
        &props[TF_AWS_API_GATEWAY_METHOD].cfn_resources,
        &props[TF_AWS_API_GATEWAY_INTEGRATION_RESPONSE].cfn_resources,
        &mut cfn.arena,
    );

    if !sam_metadata_resources.is_empty() {
        tracing::debug!(
            "Enrich the mapped resources with the sam metadata information and generate Makefile"
        );
        enrich::enrich_resources_and_generate_makefile(
            &sam_metadata_resources,
            &mut cfn,
            &lambda_code_map,
            &EnrichContext {
                output_directory_path: ctx.output_directory_path,
                terraform_application_dir: ctx.terraform_application_dir,
                project_root_dir: ctx.project_root_dir,
                mount_symlinks: ctx.mount_symlinks,
                python_command_name: ctx.python_command_name,
            },
            &arena,
        )?;
    } else {
        tracing::debug!(
            "There is no sam metadata resources, no enrichment or Makefile is required"
        );
    }

    check_dummy_remote_values(&cfn)?;

    let mut resources = Map::new();
    for (logical_id, idx) in &cfn.resources {
        check_serializable(&cfn, *idx)?;
        resources.insert(logical_id.clone(), cfn.arena[*idx].clone());
    }
    cfn_dict.insert("Resources".into(), Value::Object(resources));
    Ok(Value::Object(cfn_dict))
}

/// Upstream leaves the `*_config_value` reference lists in a code dict that no S3 object or
/// sam metadata resource replaced, and `json.dump` then fails on them.
fn check_serializable(cfn: &CfnResources, idx: usize) -> Result<()> {
    let Some(config) = cfn.code_config.get(&idx) else {
        return Ok(());
    };
    let resource = &cfn.arena[idx];
    let Some(code_prop) = cfn_code_property(str_field(resource, "Type")) else {
        return Ok(());
    };
    if !resource
        .get("Properties")
        .and_then(|p| p.get(code_prop))
        .is_some_and(Value::is_object)
    {
        return Ok(());
    }
    let kind = match config.values().next().and_then(|v| v.first()) {
        Some(Resolved::Constant(_)) => "ConstantValue",
        _ => "ResolvedReference",
    };
    Err(PrepareError::unexpected(
        "TypeError",
        format!("Object of type {kind} is not JSON serializable"),
    ))
}

/// `_handle_linking`.
fn handle_linking(
    props: &IndexMap<&'static str, ResourceProperties>,
    arena: &ModuleArena,
    cfn: &mut [Value],
) -> Result<()> {
    for spec in RESOURCE_LINKS
        .iter()
        .chain(MULTIPLE_DESTINATIONS_RESOURCE_LINKS)
    {
        let mut destinations: IndexMap<String, Value> = IndexMap::new();
        for dest in spec.destinations {
            for (k, v) in &props[dest].terraform_resources {
                destinations.insert(k.clone(), v.clone());
            }
        }
        linking::link(spec, arena, &props[spec.source], &destinations, cfn)?;
    }
    Ok(())
}

/// `_add_metadata_resource_to_metadata_list`: metadata resources naming their resource go
/// last so they override the ones matched by artifact path.
fn add_metadata_resource_to_metadata_list(
    resource: SamMetadataResource,
    list: &mut Vec<SamMetadataResource>,
) {
    if get_sam_metadata_planned_resource_value_attribute(
        &resource.resource,
        SAM_METADATA_RESOURCE_NAME_ATTRIBUTE,
    )
    .is_some_and(truthy)
    {
        list.push(resource);
    } else {
        list.insert(0, resource);
    }
}

/// `LambdaFunctionProperties` / `LambdaLayerVersionProperties.add_lambda_resources_to_code_map`.
fn add_lambda_resources_to_code_map(
    resource_type: &str,
    translated: &Value,
    idx: usize,
    logical_id: &str,
    config_resource: &TfResource,
    arena: &ModuleArena,
    map: &mut LambdaCodeMap,
) -> Result<()> {
    let props = translated.get("Properties");
    let (prefix, tf_code_property, planned) = if resource_type == TF_AWS_LAMBDA_FUNCTION {
        match props.and_then(|p| p.get("PackageType")) {
            None => ("zip", "filename", props.and_then(|p| p.get("Code"))),
            Some(Value::String(s)) if s == ZIP => {
                ("zip", "filename", props.and_then(|p| p.get("Code")))
            }
            Some(Value::String(s)) if s == IMAGE => (
                "image",
                "image_uri",
                props
                    .and_then(|p| p.get("Code"))
                    .and_then(|c| c.get("ImageUri")),
            ),
            // upstream: `resource_type_constants[resource_type]` -> KeyError
            Some(other) => {
                return Err(PrepareError::unexpected(
                    "KeyError",
                    crate::pyfmt::repr_value(other),
                ))
            }
        }
    } else {
        ("layer", "filename", props.and_then(|p| p.get("Content")))
    };
    add_lambda_resource_code_path_to_code_map(
        config_resource,
        prefix,
        map,
        logical_id,
        idx,
        planned,
        tf_code_property,
        arena,
    )
}

/// `code_resource_utils._add_lambda_resource_code_path_to_code_map`.
#[allow(clippy::too_many_arguments)]
fn add_lambda_resource_code_path_to_code_map(
    terraform_resource: &TfResource,
    prefix: &str,
    map: &mut LambdaCodeMap,
    logical_id: &str,
    idx: usize,
    planned: Option<&Value>,
    terraform_code_property_name: &str,
    arena: &ModuleArena,
) -> Result<()> {
    let value = match planned {
        Some(Value::String(s)) if !s.is_empty() => HashArg::Str(s.clone()),
        _ => HashArg::Refs(resolve_resource_attribute(
            arena,
            terraform_resource,
            terraform_code_property_name,
        )?),
    };
    if value.truthy() {
        let hash = format!("{prefix}_{}", value.hash());
        map.entry(hash)
            .or_default()
            .push((idx, logical_id.to_string()));
    }
    Ok(())
}

/// `_map_s3_sources_to_functions`.
fn map_s3_sources_to_functions(
    s3_hash_to_source: &IndexMap<String, S3Source>,
    cfn: &mut CfnResources,
    map: &mut LambdaCodeMap,
) {
    let entries: Vec<(String, usize)> =
        cfn.resources.iter().map(|(k, v)| (k.clone(), *v)).collect();
    for (logical_id, idx) in entries {
        let resource_type = str_field(&cfn.arena[idx], "Type").to_string();
        let Some(code_property) = cfn_code_property(&resource_type) else {
            continue;
        };
        let Some(Value::Object(code)) = cfn.arena[idx]
            .get("Properties")
            .and_then(|p| p.get(code_property))
        else {
            continue;
        };
        let config = cfn.code_config.get(&idx);
        let pick = |cfg: &str, planned: &str| -> Option<HashArg> {
            if let Some(refs) = config.and_then(|c| c.get(cfg)) {
                return Some(HashArg::Refs(refs.clone()));
            }
            code.get(planned).map(HashArg::from_value)
        };
        let bucket = pick("S3Bucket_config_value", "S3Bucket");
        let key = pick("S3Key_config_value", "S3Key");
        let (Some(bucket), Some(key)) = (bucket, key) else {
            continue;
        };
        if !bucket.truthy() || !key.truthy() {
            continue;
        }
        let Some(source) = s3_hash_to_source.get(&get_s3_object_hash(&bucket, &key)) else {
            continue;
        };
        if let Some(planned) = &source.planned {
            let tf_address = crate::pyfmt::str_opt(
                cfn.arena[idx]
                    .get("Metadata")
                    .and_then(|m| m.get("SamResourceId")),
            );
            tracing::debug!(
                "Found S3 object resource with matching bucket and key for function {}. Setting function's Code property to the matching S3 object's source: {}",
                tf_address,
                str_value(planned)
            );
            if let Some(p) = cfn.arena[idx]
                .get_mut("Properties")
                .and_then(Value::as_object_mut)
            {
                p.insert(code_property.to_string(), planned.clone());
            }
        }
        let references = match &source.planned {
            Some(p) => HashArg::from_value(p),
            None => HashArg::Refs(source.config.clone()),
        };
        let res_type = if resource_type == CFN_AWS_LAMBDA_FUNCTION {
            "zip"
        } else {
            "layer"
        };
        if references.truthy() {
            let hash = format!("{res_type}_{}", references.hash());
            map.entry(hash).or_default().push((idx, logical_id.clone()));
        }
    }
}

/// `_check_dummy_remote_values`.
fn check_dummy_remote_values(cfn: &CfnResources) -> Result<()> {
    for idx in cfn.resources.values() {
        let resource = &cfn.arena[*idx];
        let Some(code_property) = cfn_code_property(str_field(resource, "Type")) else {
            continue;
        };
        let Some(Value::Object(code)) = resource
            .get("Properties")
            .and_then(|p| p.get(code_property))
        else {
            continue;
        };
        let is_dummy = |k: &str| code.get(k).and_then(Value::as_str) == Some(REMOTE_DUMMY_VALUE);
        let address = crate::pyfmt::str_opt(
            resource
                .get("Metadata")
                .and_then(|m| m.get("SamResourceId")),
        );
        if is_dummy("S3Bucket") || is_dummy("S3Key") {
            return Err(PrepareError::Prepare(format!(
                "Lambda resource {address} is referring to an S3 bucket that is not created yet, and there is no sam \
                 metadata resource set for it to build its code locally"
            )));
        }
        if is_dummy("ImageUri") {
            return Err(PrepareError::Prepare(format!(
                "Lambda resource {address} is referring to an image uri that is not created yet, and there is no sam \
                 metadata resource set for it to build its image locally."
            )));
        }
    }
    Ok(())
}
