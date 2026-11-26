//! `processors/parsing.py`.

use serde_json::{Map, Value};

use crate::error::{Error, Result};
use crate::models::{ParsedTemplate, TemplateProcessingContext};
use crate::pipeline::TemplateProcessor;
use crate::pyval::{truthy, type_name};

/// `TemplateParsingProcessor`: builds [`ParsedTemplate`] and validates the structure.
#[derive(Debug, Default, Clone, Copy)]
pub struct TemplateParsingProcessor;

/// `fragment.get(name) or {}` as a map. A truthy non-mapping section becomes empty
/// (shortcut: upstream keeps the list/str and fails later with an AttributeError or
/// treats it as a container; no SAM template has such a section).
fn section(fragment: &Map<String, Value>, name: &str) -> Map<String, Value> {
    match fragment.get(name) {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    }
}

pub fn parse_template(fragment: &Map<String, Value>) -> ParsedTemplate {
    ParsedTemplate {
        aws_template_format_version: fragment.get("AWSTemplateFormatVersion").cloned(),
        description: fragment.get("Description").cloned(),
        parameters: section(fragment, "Parameters"),
        mappings: section(fragment, "Mappings"),
        conditions: section(fragment, "Conditions"),
        resources: fragment.get("Resources").filter(|v| !v.is_null()).cloned(),
        outputs: section(fragment, "Outputs"),
        transform: fragment.get("Transform").cloned(),
    }
}

impl TemplateProcessor for TemplateParsingProcessor {
    fn process_template(&self, ctx: &mut TemplateProcessingContext) -> Result<()> {
        let parsed = parse_template(&ctx.fragment);
        let resources = match &parsed.resources {
            None => return Err(Error::invalid("The Resources section must not be null")),
            Some(Value::Object(r)) => r,
            Some(_) => return Err(Error::invalid("The Resources section must be a mapping")),
        };
        for (id, r) in resources {
            if !(r.is_object() || r.is_array()) {
                return Err(Error::invalid(format!(
                    "[/Resources/{id}] resource definition is malformed"
                )));
            }
        }
        match ctx.fragment.get("Outputs") {
            Some(v @ (Value::Array(_) | Value::String(_) | Value::Number(_) | Value::Bool(_)))
                if truthy(v) =>
            {
                return Err(Error::no_attribute(type_name(v), "items"));
            }
            _ => {}
        }
        for (id, o) in &parsed.outputs {
            if o.is_null() {
                return Err(Error::invalid(format!(
                    "[/Outputs/{id}] 'null' values are not allowed"
                )));
            }
        }
        ctx.parsed_template = Some(parsed);
        Ok(())
    }
}
