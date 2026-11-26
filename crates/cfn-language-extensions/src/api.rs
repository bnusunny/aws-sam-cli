//! `samcli/lib/cfn_language_extensions/api.py`: the default resolver and pipeline, and
//! `process_template`.

use std::path::Path;

use serde_json::{Map, Value};

use crate::error::{Error, Result};
use crate::models::{PseudoParameterValues, ResolutionMode, TemplateProcessingContext};
use crate::pipeline::{ProcessingPipeline, TemplateProcessor};
use crate::processors::{
    ForEachProcessor, IntrinsicResolverProcessor, TemplateParsingProcessor, DELETION_POLICY,
    UPDATE_REPLACE_POLICY,
};
use crate::resolvers::IntrinsicResolver;

/// `create_default_intrinsic_resolver`.
pub fn create_default_intrinsic_resolver() -> IntrinsicResolver {
    IntrinsicResolver::with_default_resolvers()
}

/// `create_default_pipeline`: parse, `Fn::ForEach`, intrinsics, `DeletionPolicy`,
/// `UpdateReplacePolicy`.
pub fn create_default_pipeline() -> ProcessingPipeline {
    let resolver = create_default_intrinsic_resolver();
    let processors: Vec<Box<dyn TemplateProcessor>> = vec![
        Box::new(TemplateParsingProcessor),
        Box::new(ForEachProcessor::new(Some(resolver.clone()))),
        Box::new(IntrinsicResolverProcessor::new(resolver)),
        Box::new(DELETION_POLICY),
        Box::new(UPDATE_REPLACE_POLICY),
    ];
    ProcessingPipeline::new(processors)
}

/// `process_template`: expand a template (the input is not modified).
pub fn process_template(
    template: &Map<String, Value>,
    parameter_values: Option<&Map<String, Value>>,
    pseudo_parameters: Option<PseudoParameterValues>,
    resolution_mode: ResolutionMode,
) -> Result<Map<String, Value>> {
    let mut ctx = TemplateProcessingContext::new(template.clone())
        .with_parameters(parameter_values.cloned().unwrap_or_default())
        .with_pseudo(pseudo_parameters)
        .with_mode(resolution_mode);
    create_default_pipeline().process_template(&mut ctx)
}

fn as_template(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

fn read(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).map_err(|e| Error::Internal {
        class: "OSError",
        message: e.to_string(),
    })
}

/// `load_template_from_json`: a non-mapping document is `{}`.
pub fn load_template_from_json(path: &Path) -> Result<Map<String, Value>> {
    let v: Value = serde_json::from_str(&read(path)?).map_err(|e| Error::Internal {
        class: "JSONDecodeError",
        message: e.to_string(),
    })?;
    Ok(as_template(v))
}

/// `load_template_from_yaml`. Upstream uses `yaml.safe_load`, which rejects
/// CloudFormation short-form tags; this loader (sam-template, `samcli.yamlhelper`
/// semantics) accepts them.
pub fn load_template_from_yaml(path: &Path) -> Result<Map<String, Value>> {
    let v = sam_template::yaml::load_template(&read(path)?, sam_template::LoadMode::Cli).map_err(
        |e| Error::Internal {
            class: "YAMLError",
            message: e.to_string(),
        },
    )?;
    Ok(as_template(v))
}

/// `load_template`: by extension (`.json`, `.yaml`, `.yml`, `.template`).
pub fn load_template(path: &Path) -> Result<Map<String, Value>> {
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    match ext.as_str() {
        ".json" => load_template_from_json(path),
        ".yaml" | ".yml" | ".template" => load_template_from_yaml(path),
        _ => Err(Error::Internal {
            class: "ValueError",
            message: format!(
                "Unrecognized file extension '{ext}'. Supported extensions are: .json, .yaml, .yml, .template"
            ),
        }),
    }
}
