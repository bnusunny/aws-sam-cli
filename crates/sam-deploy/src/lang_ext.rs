//! The S3 half of `sam package --language-extensions`: export the *expanded* template,
//! then let `cfn_language_extensions::packaging` (the port of
//! `samcli/lib/package/language_extensions_packaging.py`) copy the uploaded artifact URIs
//! back into the original, `Fn::ForEach`-preserving template.

use serde_json::{Map, Value};

use cfn_language_extensions::packaging::{
    build_child_parameter_values, generate_and_apply_artifact_mappings,
    merge_language_extensions_s3_uris, parameter_collection_warnings,
    wrap_microvm_image_code_artifact_strings,
};
use cfn_language_extensions::LanguageExtensionResult;

pub use cfn_language_extensions::packaging::package_parameter_values;

use crate::error::{DeployError, Result};
use sam_common::console::Console;

/// Merge the exported URIs into `r.original_template` and, for dynamic artifact
/// properties, print upstream's warnings and point them at generated mappings.
fn merge_back(
    r: &LanguageExtensionResult,
    exported: &Map<String, Value>,
    console: &Console,
) -> Result<Map<String, Value>> {
    let merged = merge_language_extensions_s3_uris(
        &r.original_template,
        exported,
        &r.dynamic_artifact_properties,
    );
    if r.dynamic_artifact_properties.is_empty() {
        return Ok(merged);
    }
    for w in parameter_collection_warnings(&r.dynamic_artifact_properties) {
        console.info(&w);
    }
    let empty = Map::new();
    let resources = exported
        .get("Resources")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    generate_and_apply_artifact_mappings(merged, &r.dynamic_artifact_properties, resources)
        .map_err(|e| DeployError::User(e.to_string()))
}

impl crate::exporter::ExportContext {
    /// `CloudFormationStackResource._do_export_with_language_extensions`: the exported
    /// child template.
    pub(crate) async fn stack_export_with_language_extensions(
        &self,
        template_path: &str,
        parent_dir: &str,
        abs_template_path: &str,
        resource_id: &str,
        resource: &Map<String, Value>,
        parent_params: Option<&Map<String, Value>>,
    ) -> Result<Map<String, Value>> {
        use crate::exporter::TemplateExport;
        let text = std::fs::read_to_string(abs_template_path)?;
        let value = sam_template::yaml::load_template(&text, sam_template::LoadMode::Cli)
            .map_err(|e| DeployError::Template(e.to_string()))?;
        let mut child = match value {
            Value::Object(m) => m,
            _ => {
                return Err(DeployError::Template(format!(
                    "{abs_template_path} is not a mapping"
                )))
            }
        };
        let child_dir = crate::paths::dirname(abs_template_path);
        self.global_artifacts_pass(&mut child, &child_dir).await?;
        wrap_microvm_image_code_artifact_strings(&mut child);
        let nested = resource
            .get("Parameters")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let pv = build_child_parameter_values(parent_params, &nested);
        let result = match cfn_language_extensions::expand_language_extensions(
            &child,
            Some(&pv),
            true,
        ) {
            Ok(r) => Some(r),
            Err(e) if e.is_invalid_template() => {
                self.console.info(&format!(
                    "Language extensions expansion failed for {abs_template_path}. CloudFormation will process the AWS::LanguageExtensions transform server-side; artifact URIs inside Fn::ForEach blocks will NOT be uploaded. Error: {e}"
                ));
                None
            }
            Err(e) => {
                self.console.info(&format!(
                    "Internal error expanding language extensions for {abs_template_path}. This is a SAM CLI bug; please report at https://github.com/aws/aws-sam-cli/issues with the template. Falling back to server-side transform. Error: {e}"
                ));
                None
            }
        };
        match result {
            Some(r) if r.had_language_extensions => {
                let template = TemplateExport::from_value(
                    self,
                    template_path,
                    parent_dir,
                    Value::Object(r.expanded_template.clone()),
                )?
                .with_parent_stack_id(resource_id)
                .with_parameter_values(Some(pv));
                let exported = template.export().await?;
                merge_back(&r, &exported, &self.console)
            }
            _ => {
                TemplateExport::from_file(self, template_path, parent_dir, resource_id)?
                    .with_parameter_values(Some(pv))
                    .export()
                    .await
            }
        }
    }
}

/// `PackageContext._export_with_language_extensions` on an already-parsed template.
pub(crate) async fn export_with_language_extensions(
    ctx: &crate::exporter::ExportContext,
    template_path: &str,
    abs_template_path: &str,
    mut original: Map<String, Value>,
    parameter_values: Map<String, Value>,
) -> Result<Map<String, Value>> {
    use crate::exporter::TemplateExport;
    let template_dir = crate::paths::dirname(abs_template_path);
    ctx.global_artifacts_pass(&mut original, &template_dir)
        .await?;
    wrap_microvm_image_code_artifact_strings(&mut original);
    let result = cfn_language_extensions::expand_language_extensions(
        &original,
        Some(&parameter_values),
        true,
    )
    .map_err(|e| DeployError::PackageFailed {
        template_file: template_path.to_string(),
        ex: e.to_string(),
    })?;
    let template = TemplateExport::from_value(
        ctx,
        template_path,
        &ctx.cwd,
        Value::Object(result.expanded_template.clone()),
    )?
    .with_parameter_values(Some(parameter_values));
    let exported = template.export().await?;
    if !result.had_language_extensions {
        return Ok(exported);
    }
    merge_back(&result, &exported, &ctx.console)
}
