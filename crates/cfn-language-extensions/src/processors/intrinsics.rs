//! `api.py` `IntrinsicResolverProcessor`: pre-evaluates conditions, resolves intrinsics in
//! `Conditions`, `Resources` and `Outputs`, partially resolves entries whose condition is
//! false, and drops `AWS::NoValue` from resources.

use indexmap::IndexSet;
use serde_json::{Map, Value};

use crate::error::{Error, Result};
use crate::models::TemplateProcessingContext;
use crate::pipeline::TemplateProcessor;
use crate::pyval::{check_hashable, single_key};
use crate::resolvers::is_no_value_ref as is_no_value;
use crate::resolvers::IntrinsicResolver;
use crate::utils::is_pseudo_parameter;

const POLICY_ATTRS: [&str; 2] = ["DeletionPolicy", "UpdateReplacePolicy"];

/// `_INTRINSIC_FUNCTIONS`: one-key mappings `_remove_no_value` does not filter keys of.
const INTRINSIC_FUNCTIONS: [&str; 20] = [
    "Fn::FindInMap",
    "Fn::Join",
    "Fn::Select",
    "Fn::Split",
    "Fn::Sub",
    "Fn::If",
    "Fn::And",
    "Fn::Or",
    "Fn::Not",
    "Fn::Equals",
    "Fn::GetAtt",
    "Fn::GetAZs",
    "Fn::ImportValue",
    "Fn::Length",
    "Fn::ToJsonString",
    "Fn::Base64",
    "Fn::Cidr",
    "Fn::ForEach",
    "Ref",
    "Condition",
];

/// `IntrinsicResolverProcessor`.
#[derive(Debug, Clone)]
pub struct IntrinsicResolverProcessor {
    pub resolver: IntrinsicResolver,
}

impl TemplateProcessor for IntrinsicResolverProcessor {
    fn process_template(&self, ctx: &mut TemplateProcessingContext) -> Result<()> {
        if let Some(Value::Object(c)) = ctx.fragment.get("Conditions") {
            if !c.is_empty() {
                let c = c.clone();
                self.pre_evaluate_conditions(ctx, &c)?;
            }
        }
        self.validate_resource_conditions(ctx)?;
        if let Some(c) = ctx.fragment.get("Conditions").cloned() {
            let v = self.resolve_conditions_section(ctx, &c)?;
            ctx.fragment.insert("Conditions".into(), v);
        }
        if let Some(r) = ctx.fragment.get("Resources").cloned() {
            let v = self.resolve_section_with_conditions(ctx, &r)?;
            ctx.fragment.insert("Resources".into(), v);
        }
        if let Some(o) = ctx.fragment.get("Outputs").cloned() {
            let v = self.resolve_section_with_conditions(ctx, &o)?;
            ctx.fragment.insert("Outputs".into(), v);
        }
        if let Some(r) = ctx.fragment.get("Resources") {
            let v = remove_no_value(r, true);
            ctx.fragment.insert("Resources".into(), v);
        }
        Ok(())
    }
}

impl IntrinsicResolverProcessor {
    pub fn new(resolver: IntrinsicResolver) -> Self {
        IntrinsicResolverProcessor { resolver }
    }

    fn resolve_section_with_conditions(
        &self,
        ctx: &mut TemplateProcessingContext,
        section: &Value,
    ) -> Result<Value> {
        let Value::Object(section) = section else {
            return self.resolver.resolve_value(ctx, section);
        };
        let mut out = Map::new();
        for (id, entry) in section {
            if let Some(cond) = entry.as_object().and_then(|o| o.get("Condition")) {
                check_hashable(cond)?;
                if let Value::String(c) = cond {
                    if ctx.resolved_conditions.get(c) == Some(&false) {
                        out.insert(id.clone(), self.partial_resolve(ctx, entry));
                        continue;
                    }
                }
            }
            out.insert(id.clone(), self.resolver.resolve_value(ctx, entry)?);
        }
        Ok(Value::Object(out))
    }

    /// `_partial_resolve`: best-effort resolution of an entry whose condition is false;
    /// anything that fails to resolve becomes `AWS::NoValue` or stays as written.
    fn partial_resolve(&self, ctx: &mut TemplateProcessingContext, value: &Value) -> Value {
        match value {
            Value::Object(m) => {
                if let Some((k, inner)) = single_key(value) {
                    if k == "Ref" {
                        return self.partial_resolve_ref(ctx, inner);
                    }
                    if k.starts_with("Fn::") || k == "Condition" {
                        return self.partial_resolve_fn(ctx, k, inner, value);
                    }
                }
                Value::Object(
                    m.iter()
                        .map(|(k, v)| (k.clone(), self.partial_resolve(ctx, v)))
                        .collect(),
                )
            }
            Value::Array(a) => {
                Value::Array(a.iter().map(|v| self.partial_resolve(ctx, v)).collect())
            }
            other => other.clone(),
        }
    }

    fn partial_resolve_ref(&self, ctx: &mut TemplateProcessingContext, inner: &Value) -> Value {
        if let Value::String(s) = inner {
            if !is_pseudo_parameter(s) {
                return no_value();
            }
        }
        let r = crate::resolvers::one("Ref", inner.clone());
        self.resolver
            .resolve_value(ctx, &r)
            .unwrap_or_else(|_| no_value())
    }

    fn partial_resolve_fn(
        &self,
        ctx: &mut TemplateProcessingContext,
        key: &str,
        inner: &Value,
        value: &Value,
    ) -> Value {
        match self.resolver.resolve_value(ctx, value) {
            Ok(v) => v,
            Err(_) if key == "Fn::FindInMap" => self.partial_resolve_find_in_map(ctx, value),
            Err(_) if key == "Fn::ToJsonString" => no_value(),
            Err(_) => crate::resolvers::one(key, self.partial_resolve(ctx, inner)),
        }
    }

    fn partial_resolve_find_in_map(
        &self,
        ctx: &mut TemplateProcessingContext,
        value: &Value,
    ) -> Value {
        let args = match value.get("Fn::FindInMap") {
            Some(Value::Array(a)) if a.len() >= 3 => a,
            _ => return value.clone(),
        };
        let resolved: Vec<Value> = args.iter().map(|a| self.partial_resolve(ctx, a)).collect();
        let wrapped = crate::resolvers::one("Fn::FindInMap", Value::Array(resolved.clone()));
        if resolved[..3].iter().any(is_no_value) {
            return wrapped;
        }
        if resolved[..3].iter().all(Value::is_string) {
            return self
                .resolver
                .resolve_value(ctx, &wrapped)
                .unwrap_or(wrapped);
        }
        wrapped
    }

    /// `_validate_resource_conditions`.
    fn validate_resource_conditions(&self, ctx: &TemplateProcessingContext) -> Result<()> {
        let Some(Value::Object(resources)) = ctx.fragment.get("Resources") else {
            return Ok(());
        };
        let conditions = ctx.fragment.get("Conditions");
        for (id, r) in resources {
            if let Some(Value::String(c)) = r.as_object().and_then(|o| o.get("Condition")) {
                let present = match conditions {
                    Some(Value::Object(m)) => m.contains_key(c),
                    // `not conditions or c not in conditions` for a truthy non-mapping:
                    // shortcut, only mappings are supported.
                    _ => false,
                };
                if !present {
                    return Err(Error::invalid(format!(
                        "Resource '{id}' references non-existent condition '{c}'"
                    )));
                }
            }
        }
        Ok(())
    }

    /// `_pre_evaluate_conditions`: cycle check, then evaluate every condition once.
    fn pre_evaluate_conditions(
        &self,
        ctx: &mut TemplateProcessingContext,
        conditions: &Map<String, Value>,
    ) -> Result<()> {
        if let Some(p) = ctx.parsed_template.as_mut() {
            p.conditions = conditions.clone();
        }
        let dependencies: Vec<(String, IndexSet<String>)> = conditions
            .iter()
            .map(|(k, v)| {
                let mut d = IndexSet::new();
                extract_condition_dependencies(v, &mut d);
                (k.clone(), d)
            })
            .collect();
        let deps_of = |n: &str| dependencies.iter().find(|(k, _)| k == n).map(|(_, d)| d);
        let mut visited: IndexSet<String> = IndexSet::new();
        let mut stack: IndexSet<String> = IndexSet::new();
        fn detect<'a>(
            node: &str,
            path: &mut Vec<String>,
            visited: &mut IndexSet<String>,
            stack: &mut IndexSet<String>,
            deps_of: &dyn Fn(&str) -> Option<&'a IndexSet<String>>,
            conditions: &Map<String, Value>,
        ) -> Option<Vec<String>> {
            if stack.contains(node) {
                let start = path.iter().position(|p| p == node).unwrap_or(0);
                return Some(path[start..].to_vec());
            }
            if visited.contains(node) {
                return None;
            }
            visited.insert(node.to_string());
            stack.insert(node.to_string());
            path.push(node.to_string());
            if let Some(ds) = deps_of(node) {
                for d in ds {
                    if conditions.contains_key(d) {
                        if let Some(c) = detect(d, path, visited, stack, deps_of, conditions) {
                            return Some(c);
                        }
                    }
                }
            }
            path.pop();
            stack.shift_remove(node);
            None
        }
        for name in conditions.keys() {
            let mut path = Vec::new();
            if let Some(mut cycle) = detect(
                name,
                &mut path,
                &mut visited,
                &mut stack,
                &deps_of,
                conditions,
            ) {
                cycle.push(cycle[0].clone());
                return Err(Error::invalid(format!(
                    "Found circular condition dependency: {}",
                    cycle.join(" -> ")
                )));
            }
        }
        for name in conditions.keys() {
            if !ctx.resolved_conditions.contains_key(name) {
                let r = crate::resolvers::one("Condition", Value::String(name.clone()));
                self.resolver.resolve_value(ctx, &r)?;
            }
        }
        Ok(())
    }

    fn resolve_conditions_section(
        &self,
        ctx: &mut TemplateProcessingContext,
        conditions: &Value,
    ) -> Result<Value> {
        let Value::Object(m) = conditions else {
            return Ok(conditions.clone());
        };
        let mut out = Map::new();
        for (k, v) in m {
            out.insert(k.clone(), self.resolve_condition_value(ctx, v)?);
        }
        Ok(Value::Object(out))
    }

    /// `_resolve_condition_value`: keep the boolean structure, resolve what is inside.
    fn resolve_condition_value(
        &self,
        ctx: &mut TemplateProcessingContext,
        value: &Value,
    ) -> Result<Value> {
        match value {
            Value::Object(m) => {
                if let Some((k, args)) = single_key(value) {
                    return match k {
                        "Condition" => Ok(value.clone()),
                        "Fn::Equals" | "Fn::And" | "Fn::Or" | "Fn::Not" => Ok(
                            crate::resolvers::one(k, self.resolve_condition_value(ctx, args)?),
                        ),
                        _ => self.resolver.resolve_value(ctx, value),
                    };
                }
                let mut out = Map::new();
                for (k, v) in m {
                    out.insert(k.clone(), self.resolve_condition_value(ctx, v)?);
                }
                Ok(Value::Object(out))
            }
            Value::Array(a) => Ok(Value::Array(
                a.iter()
                    .map(|v| self.resolve_condition_value(ctx, v))
                    .collect::<Result<_>>()?,
            )),
            other => Ok(other.clone()),
        }
    }
}

fn no_value() -> Value {
    crate::resolvers::one("Ref", Value::String("AWS::NoValue".into()))
}

/// `_extract_condition_dependencies`.
fn extract_condition_dependencies(value: &Value, out: &mut IndexSet<String>) {
    match value {
        Value::Object(m) => {
            if let Some((k, inner)) = single_key(value) {
                if k == "Condition" {
                    if let Value::String(s) = inner {
                        out.insert(s.clone());
                    }
                } else {
                    extract_condition_dependencies(inner, out);
                }
            } else {
                for v in m.values() {
                    extract_condition_dependencies(v, out);
                }
            }
        }
        Value::Array(a) => a
            .iter()
            .for_each(|v| extract_condition_dependencies(v, out)),
        _ => {}
    }
}

/// `_remove_no_value`.
pub fn remove_no_value(value: &Value, preserve_policy_attrs: bool) -> Value {
    match value {
        Value::Object(m) => {
            if let Some((k, inner)) = single_key(value) {
                if INTRINSIC_FUNCTIONS.contains(&k) {
                    return match inner {
                        Value::Array(a) => crate::resolvers::one(
                            k,
                            Value::Array(
                                a.iter()
                                    .map(|v| remove_no_value(v, preserve_policy_attrs))
                                    .collect(),
                            ),
                        ),
                        Value::Object(_) => {
                            crate::resolvers::one(k, remove_no_value(inner, preserve_policy_attrs))
                        }
                        _ => value.clone(),
                    };
                }
            }
            let mut out = Map::new();
            for (k, v) in m {
                if preserve_policy_attrs && POLICY_ATTRS.contains(&k.as_str()) {
                    out.insert(k.clone(), remove_no_value(v, false));
                    continue;
                }
                if is_no_value(v) || v.is_null() {
                    continue;
                }
                out.insert(k.clone(), remove_no_value(v, preserve_policy_attrs));
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(
            a.iter()
                .filter(|v| !is_no_value(v) && !v.is_null())
                .map(|v| remove_no_value(v, preserve_policy_attrs))
                .collect(),
        ),
        other => other.clone(),
    }
}
