//! CloudFormation / SAM template model.
//!
//! The document is kept as an order-preserving `serde_json::Value` tree (CloudFormation
//! is JSON-shaped; YAML short-form tags such as `!Ref` are normalised to their long
//! `{"Ref": ...}` form at parse time), with typed views over the parts every consumer
//! needs: resources, parameters, globals and intrinsic functions.
//!
//! Upstream: `samcli/yamlhelper.py`, `samtranslator/yaml_helper.py`,
//! `samcli/lib/intrinsic_resolver`, `samcli/lib/providers`.

pub mod intrinsics;
pub mod logical_id;
pub mod py27;
pub mod pyjson;
pub mod pyyaml;
pub mod yaml;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use intrinsics::Intrinsic;
pub use logical_id::LogicalIdGenerator;
pub use yaml::{LoadMode, NonStringKeys};

#[derive(Debug, thiserror::Error)]
pub enum TemplateError {
    #[error("template is not valid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Yaml(#[from] yaml::YamlError),
    #[error("template is missing the Resources section")]
    NoResources,
}

/// The SAM transform identifier.
pub const SAM_TRANSFORM: &str = "AWS::Serverless-2016-10-31";

/// A whole template. Unknown top-level keys are kept in `extra`, so a round trip does
/// not drop anything.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Template {
    #[serde(
        rename = "AWSTemplateFormatVersion",
        skip_serializing_if = "Option::is_none"
    )]
    pub aws_template_format_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transform: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub globals: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub parameters: Map<String, Value>,
    pub resources: IndexMap<String, Resource>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// One entry under `Resources`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Resource {
    #[serde(rename = "Type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub properties: Option<Value>,
    #[serde(flatten)]
    pub attributes: Map<String, Value>,
}

impl Template {
    pub fn from_json(text: &str) -> Result<Self, TemplateError> {
        Self::from_value(serde_json::from_str(text)?)
    }

    /// Parse JSON or YAML (CloudFormation short-form tags included) the way the given
    /// upstream loader does; see [`yaml::load_template`].
    pub fn parse(text: &str, mode: LoadMode) -> Result<Self, TemplateError> {
        Self::from_value(yaml::load_template(text, mode)?)
    }

    pub fn from_value(value: Value) -> Result<Self, TemplateError> {
        if value.get("Resources").is_none() {
            return Err(TemplateError::NoResources);
        }
        Ok(serde_json::from_value(value)?)
    }

    /// The template as a JSON value (document key order kept).
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).expect("a Template always serializes")
    }

    /// True when the template declares the SAM transform (as a string or in a list).
    pub fn is_sam(&self) -> bool {
        match &self.transform {
            Some(Value::String(s)) => s == SAM_TRANSFORM,
            Some(Value::Array(items)) => items.iter().any(|v| v.as_str() == Some(SAM_TRANSFORM)),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sam_function_and_detects_transform() {
        let t = Template::from_json(
            r#"{
              "Transform": ["AWS::LanguageExtensions", "AWS::Serverless-2016-10-31"],
              "Resources": {
                "Fn": {"Type": "AWS::Serverless::Function", "Properties": {"Runtime": "python3.13"},
                       "DependsOn": "Other"}
              },
              "Outputs": {}
            }"#,
        )
        .unwrap();
        assert!(t.is_sam());
        let r = &t.resources["Fn"];
        assert_eq!(r.kind, "AWS::Serverless::Function");
        assert_eq!(r.attributes["DependsOn"], "Other");
        assert!(t.extra.contains_key("Outputs"));
    }

    #[test]
    fn missing_resources_is_an_error() {
        assert!(matches!(
            Template::from_json("{}"),
            Err(TemplateError::NoResources)
        ));
    }
}
