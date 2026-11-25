//! `processors/foreach.py`: `Fn::ForEach::<LoopName>` expansion in `Resources`,
//! `Conditions` and `Outputs` (and at the top level of each resource's `Properties`).

use std::sync::LazyLock;

use indexmap::IndexSet;
use regex::Regex;
use serde_json::{Map, Value};

use crate::error::{Error, Result};
use crate::models::TemplateProcessingContext;
use crate::pipeline::TemplateProcessor;
use crate::pyval::{py_str, single_key, split_commas};
use crate::resolvers::IntrinsicResolver;
use crate::utils::{is_foreach_key, FOREACH_PREFIX, FOREACH_REQUIRED_ELEMENTS};

/// `ForEachProcessor.MAX_FOREACH_NESTING_DEPTH`.
pub const MAX_FOREACH_NESTING_DEPTH: usize = 5;

static DYNAMIC_REF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\{\{resolve:(ssm|ssm-secure|secretsmanager):[^}]+\}\}").expect("regex")
});
static NON_ALNUM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^a-zA-Z0-9]").expect("regex"));

const COLLECTION_WORKAROUND: &str = "Workaround: Use a parameter instead:\n  Parameters:\n    CollectionValues:\n      Type: CommaDelimitedList\n\n  Fn::ForEach::MyLoop:\n    - Item\n    - !Ref CollectionValues\n    - ...\n\nThen provide the value: sam build --parameter-overrides CollectionValues=\"Value1,Value2,Value3\"";

fn layout(key: &str) -> Error {
    Error::invalid(format!("{key} layout is incorrect"))
}

fn unresolvable_collection(reason: &str, detail: &str) -> Error {
    Error::invalid(format!(
        "Unable to resolve Fn::ForEach collection locally. {reason}\n\n{detail}\n\n{COLLECTION_WORKAROUND}"
    ))
}

/// `get_foreach_loop_name`: `Fn::ForEach::Services` -> `Services`.
pub fn get_foreach_loop_name(key: &str) -> Option<&str> {
    key.strip_prefix(FOREACH_PREFIX)
}

/// `ForEachProcessor`. Collections that are not literal lists go through the intrinsic
/// resolver when one is given.
#[derive(Debug, Clone, Default)]
pub struct ForEachProcessor {
    pub intrinsic_resolver: Option<IntrinsicResolver>,
}

impl TemplateProcessor for ForEachProcessor {
    fn process_template(&self, ctx: &mut TemplateProcessingContext) -> Result<()> {
        validate_nesting_depth(&ctx.fragment)?;
        if let Some(c) = ctx.fragment.get("Conditions").cloned() {
            let processed = self.process_section(&c, ctx, &[])?;
            if crate::pyval::truthy(&processed) {
                ctx.fragment.insert("Conditions".into(), processed);
            } else {
                ctx.fragment.shift_remove("Conditions");
            }
        }
        if let Some(r) = ctx.fragment.get("Resources").cloned() {
            let processed = self.process_resources_section(&r, ctx)?;
            ctx.fragment.insert("Resources".into(), processed);
        }
        if let Some(o) = ctx.fragment.get("Outputs").cloned() {
            let processed = self.process_section(&o, ctx, &[])?;
            if crate::pyval::truthy(&processed) {
                ctx.fragment.insert("Outputs".into(), processed);
            } else {
                ctx.fragment.shift_remove("Outputs");
            }
        }
        Ok(())
    }
}

fn merge_expanded(
    result: &mut Map<String, Value>,
    expanded: Map<String, Value>,
    key: &str,
) -> Result<()> {
    let mut collisions: Vec<&String> = expanded
        .keys()
        .filter(|k| result.contains_key(*k))
        .collect();
    if !collisions.is_empty() {
        collisions.sort();
        let list = collisions
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(Error::invalid(format!(
            "Fn::ForEach expansion in '{key}' produced logical IDs that conflict with existing entries: {list}"
        )));
    }
    result.extend(expanded);
    Ok(())
}

/// `{**resource, "Properties": process_section(resource["Properties"])}` for a mapping
/// with `Properties`; anything else unchanged.
fn with_processed_properties(
    p: &ForEachProcessor,
    value: Value,
    ctx: &mut TemplateProcessingContext,
) -> Result<Value> {
    match value {
        Value::Object(mut r) if r.contains_key("Properties") => {
            let props = r["Properties"].clone();
            r.insert("Properties".into(), p.process_section(&props, ctx, &[])?);
            Ok(Value::Object(r))
        }
        other => Ok(other),
    }
}

impl ForEachProcessor {
    pub fn new(intrinsic_resolver: Option<IntrinsicResolver>) -> Self {
        ForEachProcessor { intrinsic_resolver }
    }

    fn process_resources_section(
        &self,
        section: &Value,
        ctx: &mut TemplateProcessingContext,
    ) -> Result<Value> {
        let Value::Object(section) = section else {
            return Ok(section.clone());
        };
        let mut result = Map::new();
        for (key, value) in section {
            if is_foreach_key(key) {
                let (ident, coll) = self.validate_and_resolve(key, value, ctx, &[])?;
                let expanded = self.expand(key, value, ctx, &[], &ident, &coll)?;
                let mut processed = Map::new();
                for (k, v) in expanded {
                    processed.insert(k, with_processed_properties(self, v, ctx)?);
                }
                merge_expanded(&mut result, processed, key)?;
            } else {
                result.insert(
                    key.clone(),
                    with_processed_properties(self, value.clone(), ctx)?,
                );
            }
        }
        Ok(Value::Object(result))
    }

    fn process_section(
        &self,
        section: &Value,
        ctx: &mut TemplateProcessingContext,
        parents: &[String],
    ) -> Result<Value> {
        let Value::Object(section) = section else {
            return Ok(section.clone());
        };
        Ok(Value::Object(self.process_map(section, ctx, parents)?))
    }

    fn process_map(
        &self,
        section: &Map<String, Value>,
        ctx: &mut TemplateProcessingContext,
        parents: &[String],
    ) -> Result<Map<String, Value>> {
        let mut result = Map::new();
        for (key, value) in section {
            if is_foreach_key(key) {
                let (ident, coll) = self.validate_and_resolve(key, value, ctx, parents)?;
                let expanded = self.expand(key, value, ctx, parents, &ident, &coll)?;
                merge_expanded(&mut result, expanded, key)?;
            } else {
                result.insert(key.clone(), value.clone());
            }
        }
        Ok(result)
    }

    /// `_validate_and_resolve_foreach`: `(identifier, resolved collection)`.
    fn validate_and_resolve(
        &self,
        key: &str,
        value: &Value,
        ctx: &mut TemplateProcessingContext,
        parents: &[String],
    ) -> Result<(String, Vec<Value>)> {
        let Some(items) = value
            .as_array()
            .filter(|a| a.len() == FOREACH_REQUIRED_ELEMENTS)
        else {
            return Err(layout(key));
        };
        let ident = match &items[0] {
            Value::String(s) if !s.is_empty() => s.clone(),
            _ => return Err(layout(key)),
        };
        let params = parameter_names(ctx);
        if params.contains(&ident) {
            return Err(Error::invalid(format!(
                "{key}: identifier '{ident}' conflicts with parameter name"
            )));
        }
        if parents.contains(&ident) {
            return Err(Error::invalid(format!(
                "{key}: identifier '{ident}' conflicts with another loop identifier"
            )));
        }
        let loop_name = get_foreach_loop_name(key).unwrap_or_default();
        if params.contains(loop_name) {
            return Err(Error::invalid(format!(
                "{key}: loop name '{loop_name}' conflicts with parameter name"
            )));
        }
        if !items[2].is_object() {
            return Err(layout(key));
        }
        match self.resolve_collection(&items[1], ctx)? {
            Value::Array(a) => Ok((ident, a)),
            _ => Err(layout(key)),
        }
    }

    /// `_expand_foreach`.
    fn expand(
        &self,
        key: &str,
        value: &Value,
        ctx: &mut TemplateProcessingContext,
        parents: &[String],
        ident: &str,
        collection: &[Value],
    ) -> Result<Map<String, Value>> {
        let body = &value[2];
        let mut current: Vec<String> = parents.to_vec();
        current.push(ident.to_string());
        let mut result = Map::new();
        for item in collection {
            let item_str = foreach_str(item);
            let expanded = substitute_identifier(body, ident, &item_str);
            let expanded = match expanded {
                Value::Object(m) => self.process_map(&m, ctx, &current)?,
                // A body is always a mapping (validated), and substitution keeps it one.
                _ => Map::new(),
            };
            merge_expanded(&mut result, expanded, key)?;
        }
        Ok(result)
    }

    /// `_resolve_collection`.
    fn resolve_collection(
        &self,
        collection: &Value,
        ctx: &mut TemplateProcessingContext,
    ) -> Result<Value> {
        if let Value::Array(items) = collection {
            validate_collection_items(items)?;
            return Ok(collection.clone());
        }
        validate_collection_resolvability(collection)?;
        match &self.intrinsic_resolver {
            Some(r) => match r.resolve_value(ctx, collection)? {
                Value::String(s) if s.contains(',') => Ok(Value::Array(split_commas(&s))),
                other => Ok(other),
            },
            None => Ok(collection.clone()),
        }
    }
}

/// `_to_string` of a collection item.
fn foreach_str(v: &Value) -> String {
    match v {
        Value::Bool(b) => if *b { "true" } else { "false" }.into(),
        other => py_str(other),
    }
}

/// `_substitute_identifier`: `${Id}` -> value, `&{Id}` -> value without
/// non-alphanumerics, `{"Ref": Id}` -> value; keys included.
pub fn substitute_identifier(template: &Value, ident: &str, value: &str) -> Value {
    match template {
        Value::String(s) => Value::String(substitute_str(s, ident, value)),
        Value::Object(m) => {
            if let Some(("Ref", Value::String(t))) = single_key(template) {
                if t == ident {
                    return Value::String(value.to_string());
                }
            }
            let mut out = Map::with_capacity(m.len());
            for (k, v) in m {
                out.insert(
                    substitute_str(k, ident, value),
                    substitute_identifier(v, ident, value),
                );
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(
            a.iter()
                .map(|v| substitute_identifier(v, ident, value))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn substitute_str(s: &str, ident: &str, value: &str) -> String {
    let r = s.replace(&format!("${{{ident}}}"), value);
    r.replace(&format!("&{{{ident}}}"), &NON_ALNUM.replace_all(value, ""))
}

/// `_get_parameter_names`: declared parameters (fragment and parsed template).
fn parameter_names(ctx: &TemplateProcessingContext) -> IndexSet<String> {
    let mut names = IndexSet::new();
    if let Some(Value::Object(p)) = ctx.fragment.get("Parameters") {
        names.extend(p.keys().cloned());
    }
    if let Some(p) = &ctx.parsed_template {
        names.extend(p.parameters.keys().cloned());
    }
    names
}

/// `_validate_collection_resolvability`.
fn validate_collection_resolvability(collection: &Value) -> Result<()> {
    if let Some((k, target)) = single_key(collection) {
        if matches!(
            k,
            "Fn::GetAtt" | "!GetAtt" | "Fn::ImportValue" | "!ImportValue"
        ) {
            return Err(unresolvable_collection(
                &format!(
                    "The collection uses '{k}' which requires deployed resources and cannot be resolved locally."
                ),
                &format!("Target: {}", py_str(target)),
            ));
        }
    }
    if let Value::String(s) = collection {
        check_dynamic_reference(s)?;
    }
    Ok(())
}

fn validate_collection_items(items: &[Value]) -> Result<()> {
    for item in items {
        match item {
            Value::Object(_) => validate_collection_resolvability(item)?,
            Value::String(s) => check_dynamic_reference(s)?,
            Value::Array(a) => validate_collection_items(a)?,
            _ => {}
        }
    }
    Ok(())
}

fn check_dynamic_reference(value: &str) -> Result<()> {
    if let Some(c) = DYNAMIC_REF.captures(value) {
        let service = c[1].to_lowercase();
        let name = match service.as_str() {
            "ssm" => "AWS Systems Manager Parameter Store",
            "ssm-secure" => "AWS Systems Manager Parameter Store (SecureString)",
            _ => "AWS Secrets Manager",
        };
        return Err(unresolvable_collection(
            &format!(
                "The collection uses a dynamic reference to {name} which requires AWS API calls and cannot be resolved locally."
            ),
            &format!("Value: {value}"),
        ));
    }
    Ok(())
}

/// `_validate_foreach_nesting_depth` over `Resources`, `Conditions` and `Outputs`.
fn validate_nesting_depth(template: &Map<String, Value>) -> Result<()> {
    let mut max = 0;
    for s in ["Resources", "Conditions", "Outputs"] {
        if let Some(v @ Value::Object(_)) = template.get(s) {
            max = max.max(foreach_depth(v, 0));
        }
    }
    if max > MAX_FOREACH_NESTING_DEPTH {
        return Err(Error::invalid(format!(
            "Fn::ForEach nesting depth of {max} exceeds the maximum allowed depth of {MAX_FOREACH_NESTING_DEPTH}. CloudFormation supports up to {MAX_FOREACH_NESTING_DEPTH} nested Fn::ForEach loops."
        )));
    }
    Ok(())
}

/// `_calculate_max_foreach_depth`.
pub fn foreach_depth(node: &Value, depth: usize) -> usize {
    match node {
        Value::Object(m) => {
            let mut max = depth;
            for (k, v) in m {
                let child = if is_foreach_key(k) {
                    match v.as_array() {
                        Some(a) if a.len() >= FOREACH_REQUIRED_ELEMENTS => {
                            foreach_depth(&a[2], depth + 1)
                        }
                        _ => depth + 1,
                    }
                } else {
                    foreach_depth(v, depth)
                };
                max = max.max(child);
            }
            max
        }
        Value::Array(a) => a
            .iter()
            .map(|v| foreach_depth(v, depth))
            .max()
            .unwrap_or(depth),
        _ => depth,
    }
}
