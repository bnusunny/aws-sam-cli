//! Validation of a samconfig document against upstream's `schema/samcli.json`
//! (copied verbatim from aws-sam-cli 1.174.1, Apache-2.0).
//!
//! Implements the draft-04 keywords that schema uses: `type`, `enum`, `properties`,
//! `patternProperties` (only the `^.+$` pattern it contains), `additionalProperties`,
//! `required`, `items`, `anyOf` and local `$ref`s. Annotation keywords are ignored.

use std::sync::OnceLock;

use serde_json::Value;

const SCHEMA_JSON: &str = include_str!("samcli.json");

fn schema() -> &'static Value {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    SCHEMA.get_or_init(|| serde_json::from_str(SCHEMA_JSON).expect("embedded schema is valid JSON"))
}

/// Validates `doc` (see [`super::SamConfig::document`]); the error names the first failing
/// location, like `jsonschema.ValidationError`.
pub fn validate(doc: &Value) -> Result<(), String> {
    check(doc, schema(), "$")
}

fn type_matches(v: &Value, ty: &str) -> bool {
    match ty {
        "object" => v.is_object(),
        "array" => v.is_array(),
        "string" => v.is_string(),
        "boolean" => v.is_boolean(),
        "null" => v.is_null(),
        "number" => v.is_number(),
        "integer" => v.is_i64() || v.is_u64(),
        _ => false,
    }
}

fn check(v: &Value, s: &Value, at: &str) -> Result<(), String> {
    if let Some(r) = s.get("$ref").and_then(Value::as_str) {
        let target = r
            .strip_prefix("#/")
            .map(|p| p.split('/').fold(schema(), |node, seg| &node[seg]))
            .filter(|t| !t.is_null())
            .ok_or_else(|| format!("unresolvable $ref {r}"))?;
        return check(v, target, at);
    }
    if let Some(ty) = s.get("type") {
        let ok = match ty {
            Value::String(t) => type_matches(v, t),
            Value::Array(ts) => ts
                .iter()
                .filter_map(Value::as_str)
                .any(|t| type_matches(v, t)),
            _ => true,
        };
        if !ok {
            return Err(format!("{at}: {v} is not of type {ty}"));
        }
    }
    if let Some(choices) = s.get("enum").and_then(Value::as_array) {
        if !choices.contains(v) {
            return Err(format!(
                "{at}: {v} is not one of {}",
                Value::Array(choices.clone())
            ));
        }
    }
    if let Some(any) = s.get("anyOf").and_then(Value::as_array) {
        if !any.iter().any(|sub| check(v, sub, at).is_ok()) {
            return Err(format!(
                "{at}: {v} is not valid under any of the given schemas"
            ));
        }
    }
    if let (Some(items), Some(arr)) = (s.get("items"), v.as_array()) {
        for (i, el) in arr.iter().enumerate() {
            check(el, items, &format!("{at}[{i}]"))?;
        }
    }
    let Some(obj) = v.as_object() else {
        return Ok(());
    };
    if let Some(req) = s.get("required").and_then(Value::as_array) {
        for key in req.iter().filter_map(Value::as_str) {
            if !obj.contains_key(key) {
                return Err(format!("{at}: '{key}' is a required property"));
            }
        }
    }
    let props = s.get("properties").and_then(Value::as_object);
    let patterns = s.get("patternProperties").and_then(Value::as_object);
    for (key, val) in obj {
        let path = format!("{at}.{key}");
        let mut matched = false;
        if let Some(sub) = props.and_then(|p| p.get(key)) {
            matched = true;
            check(val, sub, &path)?;
        }
        for (pattern, sub) in patterns.into_iter().flatten() {
            // shortcut: only `^.+$` (the one pattern samcli.json uses) is understood; add a
            // regex dependency if upstream starts using others.
            assert_eq!(pattern, "^.+$", "unsupported patternProperties pattern");
            if !key.is_empty() {
                matched = true;
                check(val, sub, &path)?;
            }
        }
        if !matched {
            match s.get("additionalProperties") {
                Some(Value::Bool(false)) => {
                    return Err(format!("{at}: additional property '{key}' is not allowed"))
                }
                Some(sub @ Value::Object(_)) => check(val, sub, &path)?,
                _ => {}
            }
        }
    }
    Ok(())
}
