//! Partial intrinsics resolver (upstream `samtranslator/intrinsics/{resolver,actions,
//! resource_refs}.py`).
//!
//! Upstream mutates its input: containers are rewritten in place while it walks them, and
//! only the top-level result is returned. [`IntrinsicsResolver::resolve_parameter_refs`]
//! keeps that contract (children of the argument are rewritten, the return value is the
//! resolved top level), because later code reads the partially-resolved originals.

use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Map, Value};

use crate::error::{Cause, Error, TResult};
use crate::pyrepr;

static SUB_REF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\{([A-Za-z0-9\.]+|AWS::[A-Z][A-Za-z]*)\}").unwrap());

/// `SupportedResourceReferences`: `<LogicalId>.<Property>` -> generated logical id.
#[derive(Debug, Default, Clone)]
pub struct SupportedResourceReferences {
    refs: IndexMap<String, IndexMap<String, String>>,
}

impl SupportedResourceReferences {
    pub fn add(&mut self, logical_id: &str, property: &str, value: &str) {
        // shortcut: upstream raises ValueError on a second value; keep the first.
        self.refs
            .entry(logical_id.to_owned())
            .or_default()
            .entry(property.to_owned())
            .or_insert_with(|| value.to_owned());
    }
    pub fn get(&self, logical_id: &str, property: &str) -> Option<&str> {
        self.refs.get(logical_id)?.get(property).map(String::as_str)
    }
    pub fn len(&self) -> usize {
        self.refs.len()
    }
    pub fn is_empty(&self) -> bool {
        self.refs.is_empty()
    }
}

#[derive(Clone, Copy)]
enum Mode<'a> {
    Params(&'a Map<String, Value>),
    RefOnly(&'a Map<String, Value>),
    FindInMap(&'a Map<String, Value>),
    ResourceRefs(&'a SupportedResourceReferences),
    ResourceIdRefs(&'a IndexMap<String, String>),
}

/// `IntrinsicsResolver(parameters)` (Ref, Fn::Sub, Fn::GetAtt) or, with
/// [`IntrinsicsResolver::mappings`], the FindInMap-only resolver over `Mappings`.
#[derive(Debug, Clone, Default)]
pub struct IntrinsicsResolver {
    data: Map<String, Value>,
    find_in_map: bool,
    ref_only: bool,
}

/// `_get_parameter_value`.
fn parameter_value(params: &Map<String, Value>, name: &str) -> Option<Value> {
    match params.get(name) {
        Some(Value::String(s)) if s.starts_with("{{IntrinsicFunction:") => None,
        Some(v) => Some(v.clone()),
        None => None,
    }
}

fn single_key(v: &Value) -> Option<(&str, &Value)> {
    let m = v.as_object()?;
    if m.len() != 1 {
        return None;
    }
    m.iter().next().map(|(k, v)| (k.as_str(), v))
}

impl IntrinsicsResolver {
    pub fn new(parameters: Map<String, Value>) -> Self {
        IntrinsicsResolver {
            data: parameters,
            find_in_map: false,
            ref_only: false,
        }
    }

    /// `IntrinsicsResolver(parameters, {Ref})` (policy templates).
    pub fn ref_only(parameters: Map<String, Value>) -> Self {
        IntrinsicsResolver {
            data: parameters,
            find_in_map: false,
            ref_only: true,
        }
    }

    /// `IntrinsicsResolver(template["Mappings"], {FindInMap})`.
    pub fn mappings(mappings: Map<String, Value>) -> Self {
        IntrinsicsResolver {
            data: mappings,
            find_in_map: true,
            ref_only: false,
        }
    }

    pub fn parameters(&self) -> &Map<String, Value> {
        &self.data
    }

    fn mode(&self) -> Mode<'_> {
        if self.find_in_map {
            Mode::FindInMap(&self.data)
        } else if self.ref_only {
            Mode::RefOnly(&self.data)
        } else {
            Mode::Params(&self.data)
        }
    }

    /// `resolve_parameter_refs(_input)`: rewrites `input`'s children in place and returns
    /// the resolved value.
    pub fn resolve_parameter_refs(&self, input: &mut Value) -> TResult<Value> {
        if self.data.is_empty() {
            return Ok(input.clone());
        }
        top(input, self.mode())
    }

    /// `resolve_parameter_refs(copy.deepcopy(input))`.
    pub fn resolved(&self, input: &Value) -> TResult<Value> {
        let mut c = input.clone();
        self.resolve_parameter_refs(&mut c)
    }

    /// `resolve_sam_resource_refs(template, supported_resource_refs)`.
    pub fn resolve_sam_resource_refs(
        input: &mut Value,
        refs: &SupportedResourceReferences,
    ) -> TResult<()> {
        if refs.is_empty() {
            return Ok(());
        }
        slot(input, Mode::ResourceRefs(refs))
    }

    /// `resolve_sam_resource_id_refs(template, changed_logical_ids)`.
    pub fn resolve_sam_resource_id_refs(
        input: &mut Value,
        ids: &IndexMap<String, String>,
    ) -> TResult<()> {
        if ids.is_empty() {
            return Ok(());
        }
        slot(input, Mode::ResourceIdRefs(ids))
    }
}

/// How deep [`children`] may recurse. A substituted value is resolved again, as upstream
/// does, so a self-referential parameter default (`P: {Default: [{Ref: P}]}`) recurses
/// without bound; upstream raises `RecursionError` there. The YAML loader caps nesting at
/// 512, so only such a cycle gets this deep.
const MAX_DEPTH: usize = 1000;

/// Resolve the top level without replacing `input` itself.
fn top(input: &mut Value, mode: Mode<'_>) -> TResult<Value> {
    match action(input, mode)? {
        Some(mut new) => {
            children(&mut new, mode, 0)?;
            Ok(new)
        }
        None => {
            children(input, mode, 0)?;
            Ok(input.clone())
        }
    }
}

/// Resolve `v` fully in place (used for children, which upstream reassigns).
fn slot(v: &mut Value, mode: Mode<'_>) -> TResult<()> {
    slot_at(v, mode, 0)
}

fn slot_at(v: &mut Value, mode: Mode<'_>, depth: usize) -> TResult<()> {
    if let Some(new) = action(v, mode)? {
        *v = new;
    }
    children(v, mode, depth)
}

fn children(v: &mut Value, mode: Mode<'_>, depth: usize) -> TResult<()> {
    if depth >= MAX_DEPTH {
        return Err(Error::document(Cause::invalid_template(
            "Intrinsic functions are nested too deeply to resolve (a parameter whose Default refers to itself?).",
        )));
    }
    match v {
        Value::Object(m) => {
            for (_, c) in m.iter_mut() {
                slot_at(c, mode, depth + 1)?;
            }
        }
        Value::Array(a) => {
            for c in a.iter_mut() {
                slot_at(c, mode, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// One action on `v`. `Ok(Some(new))` replaces it; `Ok(None)` means `v` was handled in
/// place (or left alone).
fn action(v: &mut Value, mode: Mode<'_>) -> TResult<Option<Value>> {
    let Some((key, _)) = single_key(v) else {
        return Ok(None);
    };
    let key = key.to_owned();
    match (mode, key.as_str()) {
        (Mode::FindInMap(maps), "Fn::FindInMap") => find_in_map(v, maps),
        (Mode::FindInMap(_), _) => Ok(None),
        (Mode::RefOnly(p), "Ref") => Ok(ref_action(v, Mode::Params(p))),
        (Mode::RefOnly(_), _) => Ok(None),
        (_, "Ref") => Ok(ref_action(v, mode)),
        (_, "Fn::Sub") => {
            sub_action(v, mode)?;
            Ok(None)
        }
        (_, "Fn::GetAtt") => {
            get_att_action(v, mode);
            Ok(None)
        }
        _ => Ok(None),
    }
}

fn ref_action(v: &Value, mode: Mode<'_>) -> Option<Value> {
    let Value::String(target) = &v["Ref"] else {
        return None;
    };
    match mode {
        Mode::Params(p) => parameter_value(p, target),
        Mode::ResourceRefs(refs) => {
            let (lid, prop) = target.split_once('.')?;
            if lid.is_empty() || prop.is_empty() {
                return None;
            }
            refs.get(lid, prop)
                .filter(|s| !s.is_empty())
                .map(|r| serde_json::json!({ "Ref": r }))
        }
        Mode::ResourceIdRefs(ids) => {
            if target.contains('.') {
                return None;
            }
            ids.get(target.as_str())
                .filter(|s| !s.is_empty())
                .map(|r| serde_json::json!({ "Ref": r }))
        }
        Mode::FindInMap(_) | Mode::RefOnly(_) => None,
    }
}

fn sub_action(v: &mut Value, mode: Mode<'_>) -> TResult<()> {
    let target = match v.get_mut("Fn::Sub") {
        Some(Value::String(s)) => s,
        Some(Value::Array(a)) => match a.first_mut() {
            Some(Value::String(s)) => s,
            _ => return Ok(()),
        },
        _ => return Ok(()),
    };
    *target = sub_all_refs(target, mode)?;
    Ok(())
}

fn sub_all_refs(text: &str, mode: Mode<'_>) -> TResult<String> {
    let mut substituted = text.to_owned();
    for caps in SUB_REF.captures_iter(text) {
        let full = caps.get(0).unwrap().as_str();
        let inner = caps.get(1).unwrap().as_str();
        let replacement: Value = match mode {
            Mode::Params(p) => parameter_value(p, inner).unwrap_or_else(|| Value::from(full)),
            Mode::ResourceRefs(refs) => {
                let parts: Vec<&str> = inner.split('.').collect();
                if parts.len() < 2 {
                    Value::from(full)
                } else {
                    match refs.get(parts[0], parts[1]).filter(|s| !s.is_empty()) {
                        Some(r) => {
                            Value::from(full.replace(&format!("{}.{}", parts[0], parts[1]), r))
                        }
                        None => Value::from(full),
                    }
                }
            }
            Mode::ResourceIdRefs(ids) => {
                let lid = inner.split('.').next().unwrap_or("");
                match ids.get(lid).filter(|s| !s.is_empty()) {
                    Some(r) => Value::from(full.replace(lid, r)),
                    None => Value::from(full),
                }
            }
            Mode::FindInMap(_) | Mode::RefOnly(_) => Value::from(full),
        };
        let Value::String(rep) = replacement else {
            return Err(Error::document(Cause::invalid_template(&format!(
                "Invalid Fn::Sub variable value {}. Fn::Sub expects all variables to be strings.",
                pyrepr::str_(&replacement)
            ))));
        };
        substituted = substituted.replacen(full, &rep, 1);
    }
    Ok(substituted)
}

fn get_att_action(v: &mut Value, mode: Mode<'_>) {
    let Some(Value::Array(items)) = v.get_mut("Fn::GetAtt") else {
        return;
    };
    if items.len() < 2 || !items.iter().all(Value::is_string) {
        return;
    }
    let joined = items
        .iter()
        .map(|s| s.as_str().unwrap())
        .collect::<Vec<_>>()
        .join(".");
    let splits: Vec<&str> = joined.split('.').collect();
    let (resolved, remaining) = match mode {
        Mode::ResourceRefs(refs) => {
            if splits.len() < 2 {
                return;
            }
            (refs.get(splits[0], splits[1]), &splits[2..])
        }
        Mode::ResourceIdRefs(ids) => (ids.get(splits[0]).map(String::as_str), &splits[1..]),
        _ => return,
    };
    if let Some(r) = resolved.filter(|s| !s.is_empty()) {
        let mut out = vec![Value::from(r)];
        out.extend(remaining.iter().map(|s| Value::from(*s)));
        *items = out;
    }
}

/// `FindInMapAction.resolve_parameter_refs`.
fn find_in_map(v: &Value, maps: &Map<String, Value>) -> TResult<Option<Value>> {
    let value = &v["Fn::FindInMap"];
    let Some(args) = value.as_array().filter(|a| a.len() == 3) else {
        return Err(Error::document(Cause::invalid_template(&format!(
            "Invalid FindInMap value {}. FindInMap expects an array with 3 values.",
            pyrepr::str_(value)
        ))));
    };
    let mut keys = Vec::with_capacity(3);
    for a in args {
        let r = if single_key(a).is_some_and(|(k, _)| k == "Fn::FindInMap") {
            find_in_map(a, maps)?.unwrap_or_else(|| a.clone())
        } else {
            a.clone()
        };
        match r {
            Value::String(s) => keys.push(s),
            _ => return Ok(None),
        }
    }
    let invalid = || {
        Error::document(Cause::invalid_template(&format!(
            "Cannot use Fn::FindInMap on Mapping '{}' which is not a a two-level map.",
            keys[0]
        )))
    };
    let Some(map) = maps.get(&keys[0]) else {
        return Ok(None);
    };
    let Some(map) = map.as_object() else {
        return Err(invalid());
    };
    let Some(level) = map.get(&keys[1]) else {
        return Ok(None);
    };
    let Some(level) = level.as_object() else {
        return Err(invalid());
    };
    Ok(level.get(&keys[2]).cloned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn params() -> IntrinsicsResolver {
        IntrinsicsResolver::new(Map::from_iter([
            ("p".to_owned(), json!("v")),
            ("AWS::Region".to_owned(), json!("us-east-1")),
        ]))
    }

    #[test]
    fn resolves_refs_and_subs_in_place() {
        let r = params();
        let mut v = json!({"A": {"Ref": "p"}, "B": {"Fn::Sub": "x-${p}-${AWS::Region}-${q}"}});
        let out = r.resolve_parameter_refs(&mut v).unwrap();
        assert_eq!(
            out,
            json!({"A": "v", "B": {"Fn::Sub": "x-v-us-east-1-${q}"}})
        );
        assert_eq!(v, out);
        let mut top = json!({"Ref": "p"});
        assert_eq!(r.resolve_parameter_refs(&mut top).unwrap(), json!("v"));
        assert_eq!(top, json!({"Ref": "p"}));
    }

    #[test]
    fn find_in_map_and_refs() {
        let m = IntrinsicsResolver::mappings(Map::from_iter([(
            "M".to_owned(),
            json!({"a": {"b": "c"}}),
        )]));
        assert_eq!(
            m.resolved(&json!({"Fn::FindInMap": ["M", "a", "b"]}))
                .unwrap(),
            "c"
        );
        let mut refs = SupportedResourceReferences::default();
        refs.add("F", "Alias", "FAliaslive");
        let mut v = json!([{"Ref": "F.Alias"}, {"Fn::GetAtt": ["F.Alias", "Arn"]}, {"Fn::Sub": "${F.Alias}"}]);
        IntrinsicsResolver::resolve_sam_resource_refs(&mut v, &refs).unwrap();
        assert_eq!(
            v,
            json!([{"Ref": "FAliaslive"}, {"Fn::GetAtt": ["FAliaslive", "Arn"]}, {"Fn::Sub": "${FAliaslive}"}])
        );
    }
}
