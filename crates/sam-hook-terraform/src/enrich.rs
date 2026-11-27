//! `hooks/prepare/enrich.py`: applies the `sam_metadata_*` null resources to the translated
//! Lambda functions and layers (build metadata, source paths) and generates the Makefile.

use std::process::{Command, Stdio};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::constants::*;
use crate::error::PrepareError;
use crate::linking::resolve_resource_attribute;
use crate::makefile::{generate_makefile, generate_makefile_rule_for_lambda_resource};
use crate::pyfmt::{isabs, normpath, os_join, repr_value, str_opt, str_value, truthy};
use crate::translate::{CfnResources, LambdaCodeMap};
use crate::types::{ModuleArena, SamMetadataResource};
use crate::utils::{
    build_cfn_logical_id, calculate_configuration_attribute_value_hash,
    get_sam_metadata_planned_resource_value_attribute, HashInput,
};

type Result<T> = std::result::Result<T, PrepareError>;

const SAM_METADATA_DOCKER_TAG_ATTRIBUTE: &str = "docker_tag";
const SAM_METADATA_DOCKER_BUILD_ARGS_ATTRIBUTE: &str = "docker_build_args";
const SAM_METADATA_DOCKER_FILE_ATTRIBUTE: &str = "docker_file";
const SAM_METADATA_RESOURCE_TYPE_ATTRIBUTE: &str = "resource_type";

/// The `resources_types_enrichment_functions` keys, in order.
const ENRICHMENT_TYPES: [&str; 3] = [
    "ZIP_LAMBDA_FUNCTION",
    "IMAGE_LAMBDA_FUNCTION",
    "LAMBDA_LAYER",
];

/// Paths and flags `enrich_resources_and_generate_makefile` takes.
#[derive(Debug, Clone)]
pub struct EnrichContext<'a> {
    pub output_directory_path: &'a str,
    pub terraform_application_dir: &'a str,
    pub project_root_dir: &'a str,
    pub mount_symlinks: bool,
    /// Overrides `_get_python_command_name` (tests).
    pub python_command_name: Option<&'a str>,
}

/// `enrich_resources_and_generate_makefile`.
pub fn enrich_resources_and_generate_makefile(
    sam_metadata_resources: &[SamMetadataResource],
    cfn: &mut CfnResources,
    lambda_code_map: &LambdaCodeMap,
    ctx: &EnrichContext<'_>,
    arena: &ModuleArena,
) -> Result<()> {
    let python_command_name = match ctx.python_command_name {
        Some(p) => p.to_string(),
        None => get_python_command_name()?,
    };
    let mut rules = Vec::new();
    let mut pending_args_files = Vec::new();
    for sam_metadata_resource in sam_metadata_resources {
        let resource_type = get_sam_metadata_planned_resource_value_attribute(
            &sam_metadata_resource.resource,
            SAM_METADATA_RESOURCE_TYPE_ATTRIBUTE,
        );
        let address = str_opt(sam_metadata_resource.resource.get("address"));
        let kind = resource_type
            .and_then(Value::as_str)
            .filter(|t| ENRICHMENT_TYPES.contains(t));
        let Some(kind) = kind else {
            let keys: Vec<String> = ENRICHMENT_TYPES.iter().map(|k| format!("'{k}'")).collect();
            return Err(PrepareError::InvalidSamMetadataProperties(format!(
                "The resource type {} found in the sam metadata resource {address} is not a correct resource \
                 type. The resource type should be one of these values dict_keys([{}])",
                str_opt(resource_type),
                keys.join(", ")
            )));
        };
        let lambda_resources =
            get_relevant_cfn_resource(sam_metadata_resource, cfn, lambda_code_map, arena)?;
        for (idx, logical_id) in lambda_resources {
            let resource = &sam_metadata_resource.resource;
            match kind {
                "ZIP_LAMBDA_FUNCTION" => {
                    enrich_zip_lambda_function(resource, cfn, idx, &logical_id, ctx)?
                }
                "IMAGE_LAMBDA_FUNCTION" => {
                    enrich_image_lambda_function(resource, cfn, idx, &logical_id, ctx)?
                }
                _ => enrich_lambda_layer(resource, cfn, idx, &logical_id, ctx)?,
            }
            let (rule, pending) = generate_makefile_rule_for_lambda_resource(
                sam_metadata_resource,
                &logical_id,
                ctx.terraform_application_dir,
                &python_command_name,
                ctx.output_directory_path,
                ctx.mount_symlinks,
            )?;
            rules.push(rule);
            pending_args_files.push(pending);
        }
    }
    tracing::debug!("Generate Makefile in {}", ctx.output_directory_path);
    generate_makefile(&rules, &pending_args_files, ctx.output_directory_path)
}

fn metadata_address(resource: &Value) -> Result<String> {
    match resource.get("address").filter(|v| truthy(v)) {
        Some(a) => Ok(str_value(a)),
        None => Err(PrepareError::Prepare(
            "Invalid Terraform plan output. The address property should not be null to any terraform resource."
                .into(),
        )),
    }
}

/// `_enrich_zip_lambda_function`.
fn enrich_zip_lambda_function(
    sam_metadata_resource: &Value,
    cfn: &mut CfnResources,
    idx: usize,
    logical_id: &str,
    ctx: &EnrichContext<'_>,
) -> Result<()> {
    let address = metadata_address(sam_metadata_resource)?;
    tracing::debug!(
        "Enrich the ZIP lambda function {} using the metadata properties defined in resource {}",
        logical_id,
        address
    );
    validate_referenced_resource_matches_sam_metadata_type(
        &cfn.arena[idx],
        sam_metadata_resource,
        &address,
        ZIP,
    )?;
    let path = get_source_code_path(
        sam_metadata_resource,
        &address,
        ctx.terraform_application_dir,
        "original_source_code",
        "source_code_property",
        "source code",
    )?;
    set_zip_metadata_resources(&mut cfn.arena[idx], &path, ctx, "Code");
    Ok(())
}

/// `_enrich_image_lambda_function`.
fn enrich_image_lambda_function(
    sam_metadata_resource: &Value,
    cfn: &mut CfnResources,
    idx: usize,
    logical_id: &str,
    ctx: &EnrichContext<'_>,
) -> Result<()> {
    let address = metadata_address(sam_metadata_resource)?;
    tracing::debug!(
        "Enrich the IMAGE lambda function {} using the metadata properties defined in resource {}",
        logical_id,
        address
    );
    validate_referenced_resource_matches_sam_metadata_type(
        &cfn.arena[idx],
        sam_metadata_resource,
        &address,
        IMAGE,
    )?;
    let docker_context = get_source_code_path(
        sam_metadata_resource,
        &address,
        ctx.terraform_application_dir,
        "docker_context",
        "docker_context_property_path",
        "docker context",
    )?;
    let docker_file = get_sam_metadata_planned_resource_value_attribute(
        sam_metadata_resource,
        SAM_METADATA_DOCKER_FILE_ATTRIBUTE,
    )
    .cloned();
    let build_args_string = get_sam_metadata_planned_resource_value_attribute(
        sam_metadata_resource,
        SAM_METADATA_DOCKER_BUILD_ARGS_ATTRIBUTE,
    );
    let invalid_args = || {
        PrepareError::InvalidSamMetadataProperties(format!(
            "The sam metadata resource {address} should contain a valid json encoded string for the lambda \
             function docker build arguments."
        ))
    };
    let mut build_args = None;
    if let Some(args) = build_args_string.filter(|v| truthy(v)) {
        let Value::String(s) = args else {
            // upstream: json.loads(non-str) -> TypeError
            return Err(PrepareError::unexpected(
                "TypeError",
                format!(
                    "the JSON object must be str, bytes or bytearray, not {}",
                    py_type_name(args)
                ),
            ));
        };
        tracing::debug!("Parse the docker build args {}", s);
        let parsed: Value = serde_json::from_str(s).map_err(|_| invalid_args())?;
        if !parsed.is_object() {
            return Err(invalid_args());
        }
        build_args = Some(parsed);
    }
    let docker_tag = get_sam_metadata_planned_resource_value_attribute(
        sam_metadata_resource,
        SAM_METADATA_DOCKER_TAG_ATTRIBUTE,
    )
    .cloned();

    let resource = &mut cfn.arena[idx];
    if let Some(props) = resource
        .get_mut("Properties")
        .and_then(Value::as_object_mut)
    {
        if props.get("Code").is_some_and(truthy) {
            props.shift_remove("Code");
        }
    }
    let metadata = ensure_metadata(resource);
    metadata.insert("SkipBuild".into(), json!(false));
    metadata.insert("DockerContext".into(), json!(docker_context));
    if let Some(f) = docker_file.filter(truthy) {
        metadata.insert("Dockerfile".into(), f);
    }
    if let Some(t) = docker_tag.filter(truthy) {
        metadata.insert("DockerTag".into(), t);
    }
    if let Some(a) = build_args.filter(truthy) {
        metadata.insert("DockerBuildArgs".into(), a);
    }
    Ok(())
}

fn py_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// `if not resource.get("Metadata", {}): resource["Metadata"] = {}`.
fn ensure_metadata(resource: &mut Value) -> &mut serde_json::Map<String, Value> {
    let obj = resource
        .as_object_mut()
        .expect("translated resources are objects");
    if !obj
        .get("Metadata")
        .is_some_and(|m| m.is_object() && truthy(m))
    {
        obj.insert("Metadata".into(), json!({}));
    }
    obj.get_mut("Metadata")
        .and_then(Value::as_object_mut)
        .expect("just inserted")
}

/// `_enrich_lambda_layer`.
fn enrich_lambda_layer(
    sam_metadata_resource: &Value,
    cfn: &mut CfnResources,
    idx: usize,
    logical_id: &str,
    ctx: &EnrichContext<'_>,
) -> Result<()> {
    let address = metadata_address(sam_metadata_resource)?;
    validate_referenced_resource_layer_matches_metadata_type(
        &cfn.arena[idx],
        sam_metadata_resource,
        &address,
    )?;
    tracing::debug!(
        "Enrich the Lambda Layer Version {} using the metadata properties defined in resource {}",
        logical_id,
        address
    );
    let path = get_source_code_path(
        sam_metadata_resource,
        &address,
        ctx.terraform_application_dir,
        "original_source_code",
        "source_code_property",
        "source code",
    )?;
    set_zip_metadata_resources(&mut cfn.arena[idx], &path, ctx, "Content");
    Ok(())
}

/// `_validate_referenced_resource_layer_matches_metadata_type`. Upstream reads
/// `resource_type` from the top level of the metadata resource (not its triggers), so the
/// message normally says `None`.
fn validate_referenced_resource_layer_matches_metadata_type(
    cfn_resource: &Value,
    sam_metadata_resource: &Value,
    address: &str,
) -> Result<()> {
    let resource_type = str_opt(sam_metadata_resource.get(SAM_METADATA_RESOURCE_TYPE_ATTRIBUTE));
    let cfn_type = cfn_resource.get("Type").and_then(Value::as_str);
    let has_props = cfn_resource.get("Properties").is_some_and(truthy);
    if cfn_type != Some(CFN_AWS_LAMBDA_LAYER_VERSION) || !has_props {
        tracing::error!(
            "The matched resource is of type {} but the type mentioned in the sam metadata resource {} is {}",
            str_opt(cfn_resource.get("Type")),
            address,
            resource_type
        );
        return Err(PrepareError::InvalidSamMetadataProperties(format!(
            "The sam metadata resource {address} is referring to a resource that does not match the resource \
             type {resource_type}."
        )));
    }
    Ok(())
}

/// `_validate_referenced_resource_matches_sam_metadata_type`.
fn validate_referenced_resource_matches_sam_metadata_type(
    cfn_resource: &Value,
    sam_metadata_resource: &Value,
    address: &str,
    expected_package_type: &str,
) -> Result<()> {
    let props = cfn_resource.get("Properties");
    let resource_type = str_opt(get_sam_metadata_planned_resource_value_attribute(
        sam_metadata_resource,
        SAM_METADATA_RESOURCE_TYPE_ATTRIBUTE,
    ));
    let package_type = props
        .and_then(|p| p.get("PackageType"))
        .cloned()
        .unwrap_or_else(|| json!(ZIP));
    if cfn_resource.get("Type").and_then(Value::as_str) != Some(CFN_AWS_LAMBDA_FUNCTION)
        || !props.is_some_and(truthy)
        || package_type.as_str() != Some(expected_package_type)
    {
        tracing::error!(
            "The matched resource is of type {}, and package type is {}, but the type mentioned in the sam metadata resource {} is {}",
            str_opt(cfn_resource.get("Type")),
            str_value(&package_type),
            address,
            resource_type
        );
        return Err(PrepareError::InvalidSamMetadataProperties(format!(
            "The sam metadata resource {address} is referring to a resource that does not match the resource \
             type {resource_type}."
        )));
    }
    Ok(())
}

/// `_get_source_code_path`: the absolute source code / docker context path from a metadata
/// resource (a path, a JSON-encoded path, list or object, or an object plus property name).
fn get_source_code_path(
    sam_metadata_resource: &Value,
    address: &str,
    project_root_dir: &str,
    src_code_property_name: &str,
    property_path_property_name: &str,
    src_code_attribute_name: &str,
) -> Result<String> {
    let invalid = |msg: String| PrepareError::InvalidSamMetadataProperties(msg);
    let mut source_code = get_sam_metadata_planned_resource_value_attribute(
        sam_metadata_resource,
        src_code_property_name,
    )
    .cloned()
    .unwrap_or(Value::Null);
    let source_code_property = get_sam_metadata_planned_resource_value_attribute(
        sam_metadata_resource,
        property_path_property_name,
    )
    .cloned();
    tracing::debug!(
        "The found {} value is {} and property value is {}",
        src_code_attribute_name,
        str_value(&source_code),
        str_opt(source_code_property.as_ref())
    );
    if !truthy(&source_code) {
        return Err(invalid(format!(
            "The sam metadata resource {address} should contain the lambda function/lambda layer \
             {src_code_attribute_name} in property {src_code_property_name}"
        )));
    }
    if let Value::String(s) = &source_code {
        if let Ok(decoded) = serde_json::from_str::<Value>(s) {
            source_code = decoded;
        }
    }
    if let Value::Array(items) = &source_code {
        let Some(first) = items.first() else {
            return Err(invalid(format!(
                "The sam metadata resource {address} should contain the lambda function/lambda layer \
                 {src_code_attribute_name} in property {src_code_property_name}, and it should not be an empty list"
            )));
        };
        if !truthy(first) {
            return Err(invalid(format!(
                "The sam metadata resource {address} should contain a valid lambda/lambda layer function \
                 {src_code_attribute_name} in property {src_code_property_name}"
            )));
        }
        source_code = first.clone();
    }
    let path_value = if let Value::Object(obj) = &source_code {
        let Some(prop) = source_code_property.as_ref().filter(|p| truthy(p)) else {
            return Err(invalid(format!(
                "The sam metadata resource {address} should contain the lambda function/lambda layer \
                 {src_code_attribute_name} property in property {property_path_property_name} as the \
                 {src_code_property_name} value is an object"
            )));
        };
        match prop.as_str().and_then(|p| obj.get(p)).filter(|v| truthy(v)) {
            Some(v) => v.clone(),
            None => {
                tracing::error!(
                    "The property {} does not exist in the extracted {} JSON object {}",
                    str_value(prop),
                    src_code_attribute_name,
                    repr_value(&source_code)
                );
                return Err(invalid(format!(
                    "The sam metadata resource {address} should contain a valid lambda function/lambda layer \
                     {src_code_attribute_name} property in property {property_path_property_name} as the \
                     {src_code_property_name} value is an object"
                )));
            }
        }
    } else {
        source_code
    };
    // shortcut: upstream crashes (TypeError in os.path.isabs) on a non-string path; this
    // reports it as the invalid-path error below.
    let invalid_path = || {
        invalid(format!(
            "The sam metadata resource {address} should contain a valid string value for the lambda \
             function/lambda layer {src_code_attribute_name} path"
        ))
    };
    let Value::String(mut path) = path_value else {
        return Err(invalid_path());
    };
    if !isabs(&path) {
        path = normpath(&os_join(project_root_dir, &path));
        tracing::debug!(
            "The calculated absolute path of {} is {}",
            src_code_attribute_name,
            path
        );
    }
    if !std::path::Path::new(&path).exists() {
        tracing::error!("The path {} does not exist", path);
        return Err(invalid_path());
    }
    Ok(path)
}

/// `_get_relevant_cfn_resource`: by `resource_name` (relative to the metadata resource's
/// module), else by the built artifact path through the code map.
fn get_relevant_cfn_resource(
    sam_metadata_resource: &SamMetadataResource,
    cfn: &CfnResources,
    lambda_code_map: &LambdaCodeMap,
    arena: &ModuleArena,
) -> Result<Vec<(usize, String)>> {
    let planned = &sam_metadata_resource.resource;
    let address = str_opt(planned.get("address"));
    let resource_name = get_sam_metadata_planned_resource_value_attribute(
        planned,
        SAM_METADATA_RESOURCE_NAME_ATTRIBUTE,
    )
    .filter(|v| truthy(v));
    let resource_type = get_sam_metadata_planned_resource_value_attribute(
        planned,
        SAM_METADATA_RESOURCE_TYPE_ATTRIBUTE,
    )
    .and_then(Value::as_str)
    .unwrap_or("");
    let Some(resource_name) = resource_name else {
        let artifact_property =
            if resource_type == "ZIP_LAMBDA_FUNCTION" || resource_type == "LAMBDA_LAYER" {
                "built_output_path"
            } else {
                "built_image_uri"
            };
        let prefix = match resource_type {
            "ZIP_LAMBDA_FUNCTION" => "zip",
            "IMAGE_LAMBDA_FUNCTION" => "image",
            _ => "layer",
        };
        let hash =
            match get_sam_metadata_planned_resource_value_attribute(planned, artifact_property)
                .filter(|v| truthy(v))
            {
                Some(v) => {
                    calculate_configuration_attribute_value_hash(HashInput::Str(&str_value(v)))
                }
                None => {
                    let refs = resolve_resource_attribute(
                        arena,
                        &sam_metadata_resource.config_resource,
                        artifact_property,
                    )?;
                    calculate_configuration_attribute_value_hash(HashInput::Resolved(&refs))
                }
            };
        let resources = lambda_code_map
            .get(&format!("{prefix}_{hash}"))
            .filter(|r| !r.is_empty());
        return match resources {
            Some(r) => Ok(r.clone()),
            None => Err(PrepareError::InvalidSamMetadataProperties(format!(
                "sam cli expects the sam metadata resource {address} to contain a resource name that will be \
                 enriched using this metadata resource"
            ))),
        };
    };
    let resource_name = str_value(resource_name);
    let full_address = match sam_metadata_resource
        .current_module_address
        .as_deref()
        .filter(|m| !m.is_empty())
    {
        Some(m) => format!("{m}.{resource_name}"),
        None => resource_name.clone(),
    };
    let logical_id = build_cfn_logical_id(&full_address);
    match cfn.resources.get(&logical_id) {
        Some(idx) if truthy(&cfn.arena[*idx]) => Ok(vec![(*idx, logical_id)]),
        _ => Err(PrepareError::InvalidSamMetadataProperties(format!(
            "There is no resource found that match the provided resource name {resource_name}"
        ))),
    }
}

/// `_set_zip_metadata_resources`.
fn set_zip_metadata_resources(
    resource: &mut Value,
    source_code_path: &str,
    ctx: &EnrichContext<'_>,
    code_property: &str,
) {
    if let Some(props) = resource
        .get_mut("Properties")
        .and_then(Value::as_object_mut)
    {
        props.insert(code_property.to_string(), json!(source_code_path));
    }
    let metadata = ensure_metadata(resource);
    metadata.insert("SkipBuild".into(), json!(false));
    metadata.insert("BuildMethod".into(), json!("makefile"));
    metadata.insert("ContextPath".into(), json!(ctx.output_directory_path));
    metadata.insert(
        "WorkingDirectory".into(),
        json!(ctx.terraform_application_dir),
    );
    metadata.insert("ProjectRootDirectory".into(), json!(ctx.project_root_dir));
}

fn python_version_regex() -> &'static Regex {
    // PYTHON_VERSION_REGEX, `re.match` (anchored at the start only)
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^Python\s*3.([7-9]|\d{2,})[\d.]*").expect("static regex"))
}

/// `_get_python_command_name`: the first of `python3`, `py3`, `python`, `py` on PATH whose
/// `--version` reports Python 3.7+.
pub fn get_python_command_name() -> Result<String> {
    for name in ["python3", "py3", "python", "py"] {
        let out = Command::new(name)
            .arg("--version")
            .stdin(Stdio::inherit())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output();
        let Ok(out) = out else { continue };
        if !out.status.success() {
            continue;
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        if python_version_regex().is_match(&stdout) {
            return Ok(name.to_string());
        }
    }
    Err(PrepareError::Prepare(
        "Python not found. Please ensure that python 3.7 or above is installed.".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata(triggers: Value) -> Value {
        json!({"address": "null_resource.sam_metadata_func", "values": {"triggers": triggers}})
    }

    // test_enrich.py::test_get_lambda_function_source_code_path_*
    #[test]
    fn source_code_path_variants() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        let expected = format!("{root}/src");
        let get = |triggers: Value| {
            get_source_code_path(
                &metadata(triggers),
                "null_resource.sam_metadata_func",
                root,
                "original_source_code",
                "source_code_property",
                "source code",
            )
        };
        assert_eq!(
            get(json!({"original_source_code": "src"})).unwrap(),
            expected
        );
        assert_eq!(
            get(json!({"original_source_code": "./src/../src"})).unwrap(),
            expected
        );
        assert_eq!(
            get(json!({"original_source_code": expected.clone()})).unwrap(),
            expected
        );
        assert_eq!(
            get(json!({"original_source_code": "[\"src\"]"})).unwrap(),
            expected
        );
        assert_eq!(
            get(json!({"original_source_code": "{\"path\": \"src\"}", "source_code_property": "path"}))
                .unwrap(),
            expected
        );
        assert_eq!(
            get(json!({"original_source_code": [{"path": "src"}], "source_code_property": "path"}))
                .unwrap(),
            expected
        );
        let err = get(json!({})).unwrap_err().to_string();
        assert_eq!(
            err,
            "The sam metadata resource null_resource.sam_metadata_func should contain the lambda \
             function/lambda layer source code in property original_source_code"
        );
        let err = get(json!({"original_source_code": "[]"}))
            .unwrap_err()
            .to_string();
        assert!(err.ends_with("and it should not be an empty list"));
        let err = get(json!({"original_source_code": "{\"path\": \"src\"}"}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("property in property source_code_property as the original_source_code value is an object"));
        let err = get(json!({"original_source_code": "missing"}))
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "The sam metadata resource null_resource.sam_metadata_func should contain a valid string value \
             for the lambda function/lambda layer source code path"
        );
    }

    #[test]
    fn python_version_regex_matches_upstream() {
        assert!(python_version_regex().is_match("Python 3.12.1\n"));
        assert!(python_version_regex().is_match("Python 3.7"));
        assert!(!python_version_regex().is_match("Python 3.6.9"));
        assert!(!python_version_regex().is_match("Python 2.7.18"));
        assert!(!python_version_regex().is_match(""));
    }
}
