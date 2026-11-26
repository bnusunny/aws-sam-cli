//! `resolvers/condition_resolver.py` and `resolvers/fn_if.py`.

use serde_json::Value;

use super::IntrinsicResolver;
use crate::error::{Error, Result};
use crate::models::TemplateProcessingContext;
use crate::pyval::{py_str, single_key, to_boolean};
use crate::utils::is_intrinsic_key;

const CONDITION_FUNCTIONS: [&str; 5] = ["Fn::Equals", "Fn::And", "Fn::Or", "Fn::Not", "Condition"];

impl IntrinsicResolver {
    /// `ConditionResolver.resolve`.
    pub(super) fn resolve_condition_fn(
        &self,
        ctx: &mut TemplateProcessingContext,
        name: &str,
        args: &Value,
    ) -> Result<Value> {
        let b = match name {
            "Fn::Equals" => self.resolve_equals(ctx, args)?,
            "Fn::And" => self.resolve_and_or(ctx, args, true)?,
            "Fn::Or" => self.resolve_and_or(ctx, args, false)?,
            "Fn::Not" => self.resolve_not(ctx, args)?,
            _ => {
                let Value::String(cond) = args else {
                    return Err(Error::invalid("Condition layout is incorrect"));
                };
                self.evaluate_condition(ctx, cond)?
            }
        };
        Ok(Value::Bool(b))
    }

    fn resolve_equals(&self, ctx: &mut TemplateProcessingContext, args: &Value) -> Result<bool> {
        let Some([a, b]) = args.as_array().map(Vec::as_slice) else {
            return Err(Error::invalid("Fn::Equals layout is incorrect"));
        };
        let v1 = self.resolve_value(ctx, a)?;
        let v2 = self.resolve_value(ctx, b)?;
        if invalid_equals_value(&v1) || invalid_equals_value(&v2) {
            return Err(Error::invalid("Intrinsic function input type is invalid"));
        }
        Ok(equals_str(&v1) == equals_str(&v2))
    }

    fn resolve_and_or(
        &self,
        ctx: &mut TemplateProcessingContext,
        args: &Value,
        and: bool,
    ) -> Result<bool> {
        let name = if and { "Fn::And" } else { "Fn::Or" };
        let items = match args.as_array() {
            Some(a) if (2..=10).contains(&a.len()) => a,
            _ => return Err(Error::invalid(format!("{name} layout is incorrect"))),
        };
        for c in items {
            validate_condition_element(c)?;
            let r = to_boolean(&self.resolve_value(ctx, c)?);
            if and && !r {
                return Ok(false);
            }
            if !and && r {
                return Ok(true);
            }
        }
        Ok(and)
    }

    fn resolve_not(&self, ctx: &mut TemplateProcessingContext, args: &Value) -> Result<bool> {
        let Some([c]) = args.as_array().map(Vec::as_slice) else {
            return Err(Error::invalid("Fn::Not layout is incorrect"));
        };
        validate_condition_element(c)?;
        Ok(!to_boolean(&self.resolve_value(ctx, c)?))
    }

    /// `_resolve_condition_reference` / `FnIfResolver._evaluate_condition` (identical).
    pub fn evaluate_condition(
        &self,
        ctx: &mut TemplateProcessingContext,
        name: &str,
    ) -> Result<bool> {
        if ctx.evaluating_conditions.contains(name) {
            return Err(Error::invalid(format!(
                "Circular condition reference detected: {name}"
            )));
        }
        if let Some(b) = ctx.resolved_conditions.get(name) {
            return Ok(*b);
        }
        let def = ctx
            .parsed_template
            .as_ref()
            .and_then(|p| p.conditions.get(name))
            .cloned()
            .ok_or_else(|| Error::invalid(format!("Condition '{name}' not found")))?;
        ctx.evaluating_conditions.insert(name.to_string());
        let resolved = self.resolve_value(ctx, &def);
        ctx.evaluating_conditions.remove(name);
        let result = to_boolean(&resolved?);
        ctx.resolved_conditions.insert(name.to_string(), result);
        Ok(result)
    }

    /// `FnIfResolver.resolve`.
    pub(super) fn resolve_if(
        &self,
        ctx: &mut TemplateProcessingContext,
        args: &Value,
    ) -> Result<Value> {
        let Some([cond, when_true, when_false]) = args.as_array().map(Vec::as_slice) else {
            return Err(Error::invalid("Fn::If layout is incorrect"));
        };
        let Value::String(cond) = cond else {
            return Err(Error::invalid("Fn::If layout is incorrect"));
        };
        let selected = if self.evaluate_condition(ctx, cond)? {
            when_true
        } else {
            when_false
        };
        if is_no_value_ref(selected) {
            return Ok(Value::Null);
        }
        self.resolve_value(ctx, selected)
    }
}

/// `{"Ref": "AWS::NoValue"}`.
pub(crate) fn is_no_value_ref(v: &Value) -> bool {
    matches!(single_key(v), Some(("Ref", Value::String(s))) if s == "AWS::NoValue")
}

/// `_is_invalid_equals_value`: a mapping that is not a one-key intrinsic.
fn invalid_equals_value(v: &Value) -> bool {
    match v {
        Value::Object(m) => !(m.len() == 1 && m.keys().next().is_some_and(|k| is_intrinsic_key(k))),
        _ => false,
    }
}

/// `str(v).lower() if isinstance(v, bool) else str(v)`.
fn equals_str(v: &Value) -> String {
    match v {
        Value::Bool(b) => if *b { "true" } else { "false" }.into(),
        other => py_str(other),
    }
}

/// `_validate_condition_element`.
fn validate_condition_element(e: &Value) -> Result<()> {
    match e {
        Value::Bool(_) => return Ok(()),
        Value::String(s) if matches!(s.to_lowercase().as_str(), "true" | "false") => return Ok(()),
        _ => {}
    }
    if let Some((k, _)) = single_key(e) {
        if CONDITION_FUNCTIONS.contains(&k) {
            return Ok(());
        }
    }
    Err(Error::invalid("Conditions can only be boolean operations"))
}
