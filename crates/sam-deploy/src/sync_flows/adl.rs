//! The auto dependency layer (`samcli/lib/bootstrap/nested_stack/`): with
//! `sam sync --dependency-layer` (the default) each supported function is built without its
//! dependencies, and the dependencies go into a layer of the
//! `AwsSamAutoDependencyLayerNestedStack` nested stack the built template gains
//! (`NestedStackManager.generate_auto_dependency_layer_stack`).

use std::path::Path;

use serde_json::{json, Map, Value};

use super::flows::{adl_layer_logical_id, adl_layer_name, update_layer_folder};
use super::FlowError;

/// `NESTED_STACK_NAME`.
pub const NESTED_STACK_NAME: &str = "AwsSamAutoDependencyLayerNestedStack";
const CREATED_BY_METADATA_KEY: &str = "CreatedBy";
const CREATED_BY_METADATA_VALUE: &str = "AWS SAM CLI sync command";
/// The CLI version `DEFAULT_TEMPLATE_BEGINNER` records (`SamCliInfo`).
const SAM_CLI_VERSION: &str = "1.174.1";

/// A built Zip function that may get a dependency layer.
pub struct AdlFunction {
    /// Full path (`function.full_path`).
    pub full_path: String,
    /// Logical id in its template (`function.name`).
    pub name: String,
    pub runtime: Option<String>,
    /// The build definition's `dependencies_dir`.
    pub dependencies_dir: String,
}

/// `generate_auto_dependency_layer_stack` for one built template: a layer per supported
/// function, written as `<build dir>/adl_nested_template.yaml`, and the template's
/// functions pointed at their layer output. Returns whether a nested stack was added.
pub fn generate_auto_dependency_layer_stack(
    template: &mut Value,
    stack_name: &str,
    build_dir: &Path,
    functions: &[AdlFunction],
) -> Result<bool, FlowError> {
    // `NestedStackBuilder()`: DEFAULT_TEMPLATE_BEGINNER, then the description and the
    // (upstream's `metadata["key"]`) created-by entry.
    let mut nested = json!({
        "AWSTemplateFormatVersion": "2010-09-09",
        "Transform": "AWS::Serverless-2016-10-31",
        "Metadata": {"SamCliInfo": SAM_CLI_VERSION},
        "Resources": {},
        "Outputs": {},
    });
    nested["Description"] = json!("AWS SAM CLI Nested Stack for Auto Dependency Layer Creation");
    nested["Metadata"]["key"] = json!(CREATED_BY_METADATA_VALUE);
    let mut added = false;
    for f in functions {
        if !super::flows::is_adl_runtime(f.runtime.as_deref()) {
            continue;
        }
        let runtime = f
            .runtime
            .clone()
            .ok_or_else(|| FlowError::InvalidRuntime(f.full_path.clone()))?;
        let layer_id = adl_layer_logical_id(&f.full_path);
        let location = update_layer_folder(
            build_dir,
            &f.dependencies_dir,
            &layer_id,
            &f.full_path,
            &runtime,
        )?;
        nested["Resources"][&layer_id] = json!({
            "Type": "AWS::Serverless::LayerVersion",
            "Properties": {
                "LayerName": adl_layer_name(stack_name, &f.full_path),
                "Description": format!("Auto created layer for dependencies of function {}", f.full_path),
                "ContentUri": location,
                "RetentionPolicy": "Delete",
                "CompatibleRuntimes": [runtime],
            },
            "Metadata": {CREATED_BY_METADATA_KEY: CREATED_BY_METADATA_VALUE},
        });
        nested["Outputs"][&layer_id] = json!({"Value": {"Ref": layer_id}});
        added = true;
        // `_add_layer`: the function's `Layers` gain the layer output.
        if let Some(props) = template
            .get_mut("Resources")
            .and_then(|r| r.get_mut(&f.name))
            .and_then(|r| r.get_mut("Properties"))
            .and_then(Value::as_object_mut)
        {
            let layers = props
                .entry("Layers")
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Value::Array(a) = layers {
                a.push(json!({"Fn::GetAtt": [NESTED_STACK_NAME, format!("Outputs.{layer_id}")]}));
            }
        }
    }
    if !added {
        return Ok(false);
    }
    let location = build_dir.join("adl_nested_template.yaml");
    // Built from plain dicts, which PyYAML dumps with sorted keys.
    std::fs::write(&location, sam_template::pyyaml::dump(&sorted(&nested)))
        .map_err(|e| FlowError::Other(e.to_string()))?;
    if let Some(Value::Object(resources)) = template.get_mut("Resources") {
        // `get_nested_stack_reference_resource` (a plain dict: dumped sorted).
        let r = json!({
            "Type": "AWS::CloudFormation::Stack",
            "DeletionPolicy": "Delete",
            "Properties": {"TemplateURL": crate::paths::path_str(&location)},
            "Metadata": {CREATED_BY_METADATA_KEY: CREATED_BY_METADATA_VALUE},
        });
        resources.insert(NESTED_STACK_NAME.into(), sorted(&r));
    }
    Ok(true)
}

/// A deep copy with every mapping's keys sorted (PyYAML's `dict` representer).
fn sorted(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            let mut out = Map::new();
            for k in keys {
                out.insert(k.clone(), sorted(&m[k]));
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layer_names() {
        // `NestedStackBuilder` (md5 of the function / stack name).
        assert_eq!(
            adl_layer_logical_id("HelloFunction"),
            "HelloFunction65dbf3a1DepLayer"
        );
        assert_eq!(
            adl_layer_name("m2-sync", "HelloFunction"),
            "m2-syncd7fc9e34-HelloFunction65dbf3a1-DepLayer"
        );
    }
}
