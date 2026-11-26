//! `resolvers/fn_ref.py`, `fn_sub.py`, `fn_find_in_map.py`, `fn_join.py`, `fn_split.py`,
//! `fn_select.py`, `fn_base64.py`, `fn_length.py`, `fn_to_json_string.py`.

use std::sync::LazyLock;

use base64::Engine;
use regex::Regex;
use serde_json::{Map, Value};

use super::{one, IntrinsicResolver};
use crate::error::{Error, Result};
use crate::models::{ResolutionMode, TemplateProcessingContext};
use crate::pyval::{as_py_int, parse_int, py_str, single_key, split_commas};
use crate::utils::{is_intrinsic_key, is_pseudo_parameter, is_unresolved_param_or_pseudo_ref};

static PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\{([^}]+)\}").expect("regex"));

fn layout(name: &str) -> Error {
    Error::invalid(format!("{name} layout is incorrect"))
}

fn partial(ctx: &TemplateProcessingContext) -> bool {
    ctx.resolution_mode == ResolutionMode::Partial
}

/// A one-key mapping whose key is `Fn::*`, `Ref` or `Condition`.
fn is_intrinsic(v: &Value) -> bool {
    single_key(v).is_some_and(|(k, _)| is_intrinsic_key(k))
}

/// `Fn::Join._to_string`.
fn join_str(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bool(b) => if *b { "true" } else { "false" }.into(),
        Value::Array(a) => a.iter().map(join_str).collect::<Vec<_>>().join(","),
        other => py_str(other),
    }
}

/// `Fn::Sub._value_to_string`.
fn sub_str(v: &Value) -> String {
    match v {
        Value::Bool(b) => if *b { "true" } else { "false" }.into(),
        Value::Array(a) => a.iter().map(sub_str).collect::<Vec<_>>().join(","),
        other => py_str(other),
    }
}

/// `x if x is not None else None` over an optional reference.
fn non_null(v: Option<&Value>) -> Option<Value> {
    v.filter(|v| !v.is_null()).cloned()
}

impl IntrinsicResolver {
    /// `FnRefResolver.resolve`.
    pub(super) fn resolve_ref(
        &self,
        ctx: &mut TemplateProcessingContext,
        args: &Value,
    ) -> Result<Value> {
        let target = if args.is_object() {
            self.resolve_value(ctx, args)?
        } else {
            args.clone()
        };
        let Value::String(target) = target else {
            return Err(layout("Ref"));
        };
        if let Some(v) = ref_parameter(ctx, &target) {
            return Ok(v);
        }
        if let Some(v) = ctx.pseudo_parameters.as_ref().and_then(|p| p.get(&target)) {
            return Ok(v);
        }
        if is_pseudo_parameter(&target) {
            return Ok(one("Ref", Value::String(target)));
        }
        if ctx.resolution_mode == ResolutionMode::Full {
            return Err(Error::unresolvable("Ref", &target));
        }
        Ok(one("Ref", Value::String(target)))
    }

    /// `FnSubResolver.resolve`.
    pub(super) fn resolve_sub(
        &self,
        ctx: &mut TemplateProcessingContext,
        args: &Value,
    ) -> Result<Value> {
        let (template, vars) = match args {
            Value::String(s) => (s.as_str(), None),
            Value::Array(a) if a.len() == 2 => match (&a[0], &a[1]) {
                (Value::String(s), Value::Object(m)) => (s.as_str(), Some(m)),
                _ => return Err(layout("Fn::Sub")),
            },
            _ => return Err(layout("Fn::Sub")),
        };
        let mut resolved = Map::new();
        if let Some(vars) = vars {
            for (k, v) in vars {
                if v.is_null() {
                    return Err(Error::invalid(format!(
                        "Fn::Sub variable '{k}' has null value"
                    )));
                }
                resolved.insert(k.clone(), self.resolve_value(ctx, v)?);
            }
        }
        let mut out = String::with_capacity(template.len());
        let mut last = 0;
        for caps in PLACEHOLDER.captures_iter(template) {
            let whole = caps.get(0).expect("match");
            out.push_str(&template[last..whole.start()]);
            last = whole.end();
            let var = &caps[1];
            if let Some(rest) = var.strip_prefix('!') {
                out.push_str("${");
                out.push_str(rest);
                out.push('}');
                continue;
            }
            match sub_variable(ctx, var, &resolved) {
                Some(v) => out.push_str(&sub_str(&v)),
                None if ctx.resolution_mode == ResolutionMode::Full => {
                    return Err(Error::unresolvable("Fn::Sub", var));
                }
                None => out.push_str(whole.as_str()),
            }
        }
        out.push_str(&template[last..]);
        Ok(Value::String(out))
    }

    /// `FnFindInMapResolver.resolve`.
    pub(super) fn resolve_find_in_map(
        &self,
        ctx: &mut TemplateProcessingContext,
        args: &Value,
    ) -> Result<Value> {
        let args = match args.as_array() {
            Some(a) if a.len() >= 3 => a,
            _ => return Err(layout("Fn::FindInMap")),
        };
        let map_name = self.resolve_value(ctx, &args[0])?;
        let top_key = self.resolve_value(ctx, &args[1])?;
        let second_key = self.resolve_value(ctx, &args[2])?;
        let keys = [&map_name, &top_key, &second_key];
        let (Value::String(m), Value::String(t), Value::String(s)) =
            (&map_name, &top_key, &second_key)
        else {
            if partial(ctx)
                && keys
                    .iter()
                    .all(|k| k.is_string() || is_unresolved_param_or_pseudo_ref(k, ctx))
            {
                let mut preserved = vec![map_name.clone(), top_key.clone(), second_key.clone()];
                if args.len() >= 4 {
                    preserved.push(args[3].clone());
                }
                return Ok(one("Fn::FindInMap", Value::Array(preserved)));
            }
            return Err(layout("Fn::FindInMap"));
        };
        let mut default: Option<&Value> = None;
        if args.len() >= 4 {
            match &args[3] {
                Value::Object(o) => default = o.get("DefaultValue"),
                Value::Null => {}
                _ => return Err(layout("Fn::FindInMap")),
            }
        }
        let mappings = ctx
            .parsed_template
            .as_ref()
            .map(|p| p.mappings.clone())
            .unwrap_or_else(|| match ctx.fragment.get("Mappings") {
                Some(Value::Object(o)) => o.clone(),
                _ => Map::new(),
            });
        let miss = |msg: String, this: &Self, ctx: &mut TemplateProcessingContext| match default {
            Some(d) => this.resolve_value(ctx, d),
            None => Err(Error::invalid(msg)),
        };
        let Some(map_data) = mappings.get(m) else {
            return miss(
                format!("Fn::FindInMap cannot find map '{m}' in Mappings"),
                self,
                ctx,
            );
        };
        let Some(top) = map_data.as_object().and_then(|d| d.get(t)) else {
            return miss(
                format!("Fn::FindInMap cannot find key '{t}' in map '{m}'"),
                self,
                ctx,
            );
        };
        let Some(result) = top.as_object().and_then(|d| d.get(s)) else {
            return miss(
                format!("Fn::FindInMap cannot find key '{s}' in map '{m}' under key '{t}'"),
                self,
                ctx,
            );
        };
        if result.is_null() {
            if let Some(d) = default {
                return self.resolve_value(ctx, d);
            }
            let rtype = current_resource_type(ctx);
            return Err(Error::invalid(format!(
                "Mappings not found in template for key /{t}/{s} on resourceType {rtype}"
            )));
        }
        Ok(result.clone())
    }

    /// `FnJoinResolver.resolve`.
    pub(super) fn resolve_join(
        &self,
        ctx: &mut TemplateProcessingContext,
        args: &Value,
    ) -> Result<Value> {
        let Some([delim, list]) = args.as_array().map(Vec::as_slice) else {
            return Err(layout("Fn::Join"));
        };
        let delim = self.resolve_value(ctx, delim)?;
        let list = self.resolve_value(ctx, list)?;
        if is_unresolved_param_or_pseudo_ref(&delim, ctx)
            || is_unresolved_param_or_pseudo_ref(&list, ctx)
        {
            if partial(ctx) {
                return Ok(one("Fn::Join", Value::Array(vec![delim, list])));
            }
            return Err(layout("Fn::Join"));
        }
        let (Value::String(d), Value::Array(items)) = (&delim, &list) else {
            return Err(layout("Fn::Join"));
        };
        Ok(Value::String(
            items.iter().map(join_str).collect::<Vec<_>>().join(d),
        ))
    }

    /// `FnSplitResolver.resolve`.
    pub(super) fn resolve_split(
        &self,
        ctx: &mut TemplateProcessingContext,
        args: &Value,
    ) -> Result<Value> {
        let Some([delim, source]) = args.as_array().map(Vec::as_slice) else {
            return Err(layout("Fn::Split"));
        };
        let Value::String(d) = self.resolve_value(ctx, delim)? else {
            return Err(layout("Fn::Split"));
        };
        if d.is_empty() {
            return Err(Error::invalid("Fn::Split delimiter cannot be empty"));
        }
        let source = self.resolve_value(ctx, source)?;
        match &source {
            Value::Object(_) if is_intrinsic(&source) => Ok(one(
                "Fn::Split",
                Value::Array(vec![Value::String(d), source]),
            )),
            Value::String(s) => Ok(Value::Array(
                s.split(d.as_str())
                    .map(|p| Value::String(p.to_string()))
                    .collect(),
            )),
            _ => Err(layout("Fn::Split")),
        }
    }

    /// `FnSelectResolver.resolve`.
    pub(super) fn resolve_select(
        &self,
        ctx: &mut TemplateProcessingContext,
        args: &Value,
    ) -> Result<Value> {
        let Some([index, source]) = args.as_array().map(Vec::as_slice) else {
            return Err(layout("Fn::Select"));
        };
        let index = self.resolve_value(ctx, index)?;
        if is_unresolved_param_or_pseudo_ref(&index, ctx) {
            if !partial(ctx) {
                return Err(layout("Fn::Select"));
            }
            let source = self.resolve_value(ctx, source)?;
            return Ok(one("Fn::Select", Value::Array(vec![index, source])));
        }
        let idx: i128 = match &index {
            Value::String(s) => parse_int(s).ok_or_else(|| layout("Fn::Select"))?,
            other => as_py_int(other).ok_or_else(|| layout("Fn::Select"))?,
        };
        let source = self.resolve_value(ctx, source)?;
        match &source {
            Value::Object(_) if is_intrinsic(&source) => {
                // `[index, source]` with `index` already converted by `int()`.
                let shown = match &index {
                    Value::String(_) => Value::from(idx as i64),
                    other => other.clone(),
                };
                Ok(one("Fn::Select", Value::Array(vec![shown, source])))
            }
            Value::Array(items) => {
                if idx < 0 || idx >= items.len() as i128 {
                    return Err(Error::invalid("Fn::Select index out of bounds"));
                }
                Ok(items[idx as usize].clone())
            }
            _ => Err(layout("Fn::Select")),
        }
    }

    /// `FnBase64Resolver.resolve`.
    pub(super) fn resolve_base64(
        &self,
        ctx: &mut TemplateProcessingContext,
        args: &Value,
    ) -> Result<Value> {
        let resolved = self.resolve_value(ctx, args)?;
        if is_unresolved_param_or_pseudo_ref(&resolved, ctx) {
            if partial(ctx) {
                return Ok(one("Fn::Base64", resolved));
            }
            return Err(layout("Fn::Base64"));
        }
        let Value::String(s) = resolved else {
            return Err(layout("Fn::Base64"));
        };
        Ok(Value::String(
            base64::engine::general_purpose::STANDARD.encode(s.as_bytes()),
        ))
    }

    /// `FnLengthResolver.resolve`.
    pub(super) fn resolve_length(
        &self,
        ctx: &mut TemplateProcessingContext,
        args: &Value,
    ) -> Result<Value> {
        let resolved = self.resolve_value(ctx, args)?;
        match &resolved {
            Value::Object(_) if is_intrinsic(&resolved) => Ok(one("Fn::Length", resolved)),
            Value::Array(a) => Ok(Value::from(a.len())),
            _ => Err(layout("Fn::Length")),
        }
    }

    /// `FnToJsonStringResolver.resolve`.
    pub(super) fn resolve_to_json_string(
        &self,
        ctx: &mut TemplateProcessingContext,
        args: &Value,
    ) -> Result<Value> {
        if !(args.is_object() || args.is_array()) {
            return Err(layout("Fn::ToJsonString"));
        }
        check_unsupported_intrinsics(args)?;
        let resolved = self.resolve_value(ctx, args)?;
        check_unresolved_non_string_intrinsics(&resolved)?;
        if !(resolved.is_object() || resolved.is_array()) {
            return Err(layout("Fn::ToJsonString"));
        }
        let opts = sam_template::pyjson::DumpOptions {
            separators: Some((",".into(), ":".into())),
            ..Default::default()
        };
        Ok(Value::String(sam_template::pyjson::dumps(&resolved, &opts)))
    }
}

/// `FnRefResolver._resolve_parameter` + `_convert_list_parameter`.
fn ref_parameter(ctx: &TemplateProcessingContext, name: &str) -> Option<Value> {
    let value = if let Some(v) = ctx.parameter_values.get(name) {
        v.clone()
    } else {
        ctx.template_parameter_default(name)?.clone()
    };
    if value.is_null() {
        return None;
    }
    if value.is_array() {
        return Some(value);
    }
    let is_list = ctx
        .parsed_template
        .as_ref()
        .and_then(|p| p.parameters.get(name))
        .and_then(Value::as_object)
        .and_then(|d| d.get("Type"))
        .and_then(Value::as_str)
        .is_some_and(|t| {
            t.starts_with("List<") || t == "CommaDelimitedList" || t.contains("List<")
        });
    match &value {
        Value::String(s) if is_list => Some(Value::Array(split_commas(s))),
        _ => Some(value),
    }
}

/// `FnSubResolver._resolve_variable`.
fn sub_variable(
    ctx: &TemplateProcessingContext,
    var: &str,
    vars: &Map<String, Value>,
) -> Option<Value> {
    if let Some(v) = vars.get(var) {
        return non_null(Some(v));
    }
    if var.contains('.') {
        return None;
    }
    let param = if let Some(v) = ctx.parameter_values.get(var) {
        non_null(Some(v))
    } else {
        non_null(ctx.template_parameter_default(var))
    };
    if param.is_some() {
        return param;
    }
    ctx.pseudo_parameters.as_ref().and_then(|p| p.get(var))
}

/// `_get_current_resource_type`: the `Type` of the first resource that has one.
fn current_resource_type(ctx: &TemplateProcessingContext) -> String {
    if let Some(Value::Object(resources)) = ctx.fragment.get("Resources") {
        for r in resources.values() {
            if let Some(t) = r.as_object().and_then(|o| o.get("Type")) {
                return py_str(t);
            }
        }
    }
    "Unknown".into()
}

/// `_check_for_unsupported_intrinsics`.
fn check_unsupported_intrinsics(v: &Value) -> Result<()> {
    match v {
        Value::Object(m) => {
            if let Some((k, inner)) = single_key(v) {
                if k == "Ref" && inner.as_str() == Some("AWS::NotificationARNs") {
                    return Err(Error::invalid(
                        "Fn::ToJsonString does not support AWS::NotificationARNs pseudo parameter",
                    ));
                }
                if matches!(k, "Fn::And" | "Fn::Or" | "Fn::Not" | "Fn::Equals") {
                    return Err(Error::invalid(format!(
                        "Fn::ToJsonString does not support {k} intrinsic function"
                    )));
                }
            }
            m.values().try_for_each(check_unsupported_intrinsics)
        }
        Value::Array(a) => a.iter().try_for_each(check_unsupported_intrinsics),
        _ => Ok(()),
    }
}

/// `_check_for_unresolved_non_string_intrinsics`.
fn check_unresolved_non_string_intrinsics(v: &Value) -> Result<()> {
    match v {
        Value::Object(m) => {
            if let Some(("Fn::Split", Value::Array(_))) = single_key(v) {
                return Err(Error::invalid(
                    "Unable to resolve Fn::Split intrinsic function",
                ));
            }
            m.values()
                .try_for_each(check_unresolved_non_string_intrinsics)
        }
        Value::Array(a) => a
            .iter()
            .try_for_each(check_unresolved_non_string_intrinsics),
        _ => Ok(()),
    }
}
