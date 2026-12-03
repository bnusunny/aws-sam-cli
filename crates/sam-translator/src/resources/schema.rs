//! A small port of the pydantic v1 validation the 2026 SAM types run through
//! `validate_properties_and_return_model` (`internal/schema_source/*`): the type
//! coercions, error kinds and messages, and `_format_all_errors`.
//!
//! shortcut: covers the field types those schema models use (str/int/float/bool,
//! `dict[str, Any]`, `list[T]`, Literal, Union, nested models with `extra = forbid`);
//! constrained types (`min_items`, regex, ...) are not ported. Extend when another
//! schema-validated SAM type needs them.

use serde_json::{Map, Number, Value};

use crate::error::{Cause, TResult};

/// A pydantic field type.
#[derive(Debug, Clone, Copy)]
pub enum Ty {
    /// `Any` / `PassThroughProp`.
    Any,
    Str,
    Int,
    Float,
    Bool,
    /// `dict[str, Any]`.
    Dict,
    List(&'static Ty),
    Lit(&'static [&'static str]),
    Union(&'static [Ty]),
    Model(&'static [Field]),
}

/// One model field: `name: ty` (`| None` when `optional`).
#[derive(Debug, Clone, Copy)]
pub struct Field {
    pub name: &'static str,
    pub ty: Ty,
    pub optional: bool,
}

pub const fn req(name: &'static str, ty: Ty) -> Field {
    Field {
        name,
        ty,
        optional: false,
    }
}

pub const fn opt(name: &'static str, ty: Ty) -> Field {
    Field {
        name,
        ty,
        optional: true,
    }
}

/// `SamIntrinsicable[str]` etc. are `Union[dict[str, Any], T]`; build them as
/// `Ty::Union(&[Ty::Dict, T])`.
pub const DICT_OR_STR: Ty = Ty::Union(&[Ty::Dict, Ty::Str]);
pub const DICT_OR_INT: Ty = Ty::Union(&[Ty::Dict, Ty::Int]);
pub const DICT_OR_FLOAT: Ty = Ty::Union(&[Ty::Dict, Ty::Float]);
pub const LIST_OF_DICT_OR_STR: Ty = Ty::List(&DICT_OR_STR);
/// `SamIntrinsicable[list[SamIntrinsicable[str]]]`.
pub const DICT_OR_LIST_OF_DICT_OR_STR: Ty = Ty::Union(&[Ty::Dict, LIST_OF_DICT_OR_STR]);

/// One pydantic error (`e.errors()` entry).
#[derive(Debug, Clone)]
pub struct PyErr {
    pub loc: Vec<String>,
    pub kind: &'static str,
    pub msg: String,
}

fn err(loc: &[String], kind: &'static str, msg: impl Into<String>) -> Vec<PyErr> {
    vec![PyErr {
        loc: loc.to_vec(),
        kind,
        msg: msg.into(),
    }]
}

/// Python `int(v)` for what JSON can hold.
fn py_int(v: &Value) -> Option<Value> {
    match v {
        Value::Bool(b) => Some(Value::from(i64::from(*b))),
        Value::Number(n) if n.is_f64() => {
            let f = n.as_f64()?;
            f.is_finite().then(|| Value::from(f.trunc() as i64))
        }
        Value::Number(_) => Some(v.clone()),
        Value::String(s) => {
            let t = s.trim().replace('_', "");
            t.parse::<i64>().ok().map(Value::from)
        }
        _ => None,
    }
}

/// Python `float(v)`.
fn py_float(v: &Value) -> Option<Value> {
    let f = match v {
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    Number::from_f64(f).map(Value::Number)
}

/// `bool_validator`.
fn py_bool(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => {
            let f = n.as_f64()?;
            if f == 1.0 {
                Some(true)
            } else if f == 0.0 {
                Some(false)
            } else {
                None
            }
        }
        Value::String(s) => match s.to_lowercase().as_str() {
            "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
            "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// `dict(v)` for a non-dict: a sequence of 2-item sequences.
fn py_dict(v: &Value) -> Option<Map<String, Value>> {
    match v {
        Value::Object(m) => Some(m.clone()),
        Value::Array(items) => {
            let mut out = Map::new();
            for i in items {
                let (k, val) = match i {
                    Value::Array(p) if p.len() == 2 => (p[0].clone(), p[1].clone()),
                    Value::String(s) if s.chars().count() == 2 => {
                        let mut c = s.chars();
                        (
                            Value::from(c.next()?.to_string()),
                            Value::from(c.next()?.to_string()),
                        )
                    }
                    _ => return None,
                };
                // dict[str, Any] keys go through the str validator.
                let k = match k {
                    Value::String(s) => s,
                    Value::Number(_) | Value::Bool(_) => crate::pyrepr::str_(&k),
                    _ => return None,
                };
                out.insert(k, val);
            }
            Some(out)
        }
        _ => None,
    }
}

/// Validate `v` against `ty` at `loc`, returning the coerced value.
pub fn validate(v: &Value, ty: &Ty, loc: &mut Vec<String>) -> Result<Value, Vec<PyErr>> {
    match ty {
        Ty::Any => Ok(v.clone()),
        Ty::Str => match v {
            Value::String(_) => Ok(v.clone()),
            Value::Number(_) | Value::Bool(_) => Ok(Value::from(crate::pyrepr::str_(v))),
            _ => Err(err(loc, "type_error.str", "str type expected")),
        },
        Ty::Int => {
            py_int(v).ok_or_else(|| err(loc, "type_error.integer", "value is not a valid integer"))
        }
        Ty::Float => {
            py_float(v).ok_or_else(|| err(loc, "type_error.float", "value is not a valid float"))
        }
        Ty::Bool => py_bool(v).map(Value::Bool).ok_or_else(|| {
            err(
                loc,
                "type_error.bool",
                "value could not be parsed to a boolean",
            )
        }),
        Ty::Dict => py_dict(v)
            .map(Value::Object)
            .ok_or_else(|| err(loc, "type_error.dict", "value is not a valid dict")),
        Ty::List(item) => {
            let Value::Array(items) = v else {
                return Err(err(loc, "type_error.list", "value is not a valid list"));
            };
            let mut out = Vec::with_capacity(items.len());
            let mut errors = Vec::new();
            for (i, x) in items.iter().enumerate() {
                loc.push(i.to_string());
                match validate_field(x, item, false, loc) {
                    Ok(x) => out.push(x),
                    Err(e) => errors.extend(e),
                }
                loc.pop();
            }
            if errors.is_empty() {
                Ok(Value::Array(out))
            } else {
                Err(errors)
            }
        }
        Ty::Lit(allowed) => match v.as_str() {
            Some(s) if allowed.contains(&s) => Ok(v.clone()),
            _ => Err(err(
                loc,
                "value_error.const",
                format!(
                    "unexpected value; permitted: {}",
                    allowed
                        .iter()
                        .map(|a| crate::pyrepr::repr_str(a))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            )),
        },
        Ty::Union(members) => {
            let mut errors = Vec::new();
            for m in *members {
                match validate(v, m, loc) {
                    Ok(x) => return Ok(x),
                    Err(e) => errors.extend(e),
                }
            }
            Err(errors)
        }
        Ty::Model(fields) => {
            let Some(m) = py_dict(v) else {
                return Err(err(loc, "type_error.dict", "value is not a valid dict"));
            };
            let mut out = Map::new();
            let mut errors = Vec::new();
            for f in *fields {
                loc.push(f.name.to_owned());
                match m.get(f.name) {
                    None if f.optional => {
                        out.insert(f.name.to_owned(), Value::Null);
                    }
                    None => errors.extend(err(loc, "value_error.missing", "field required")),
                    Some(x) => match validate_field(x, &f.ty, f.optional, loc) {
                        Ok(x) => {
                            out.insert(f.name.to_owned(), x);
                        }
                        Err(e) => errors.extend(e),
                    },
                }
                loc.pop();
            }
            for k in m.keys() {
                if !fields.iter().any(|f| f.name == k) {
                    loc.push(k.clone());
                    errors.extend(err(loc, "value_error.extra", "extra fields not permitted"));
                    loc.pop();
                }
            }
            if errors.is_empty() {
                Ok(Value::Object(out))
            } else {
                Err(errors)
            }
        }
    }
}

fn validate_field(
    v: &Value,
    ty: &Ty,
    optional: bool,
    loc: &mut Vec<String>,
) -> Result<Value, Vec<PyErr>> {
    if v.is_null() {
        if optional || matches!(ty, Ty::Any) {
            return Ok(Value::Null);
        }
        return Err(err(
            loc,
            "type_error.none.not_allowed",
            "none is not an allowed value",
        ));
    }
    validate(v, ty, loc)
}

/// `SamResourceMacro._format_all_errors`.
pub fn format_all_errors(errors: &[PyErr]) -> Vec<String> {
    const TYPE_MAPPING: &[(&str, &str)] = &[
        ("not a valid dict", "dictionary"),
        ("not a valid int", "integer"),
        ("not a valid float", "number"),
        ("not a valid list", "list"),
        ("not a valid str", "string"),
    ];
    let mut paths: Vec<(String, Vec<&str>, &PyErr)> = Vec::new();
    for e in errors {
        let path = e.loc.join(".");
        let extracted = TYPE_MAPPING
            .iter()
            .find(|(p, _)| e.msg.contains(p))
            .map(|(_, t)| *t);
        let idx = match paths.iter().position(|(p, _, _)| *p == path) {
            Some(i) => i,
            None => {
                paths.push((path, Vec::new(), e));
                paths.len() - 1
            }
        };
        if let Some(t) = extracted {
            if !paths[idx].1.contains(&t) {
                paths[idx].1.push(t);
            }
        }
    }
    paths
        .into_iter()
        .map(|(path, types, first)| {
            if types.len() > 1 {
                format!("Property '{path}' value must be {}.", types.join(" or "))
            } else if first.kind == "value_error.missing" {
                format!("Property '{path}' is required.")
            } else if first.msg.contains("extra fields not permitted") {
                format!("Property '{path}' is an invalid property.")
            } else {
                format!("Property '{path}' {}.", first.msg.to_lowercase())
            }
        })
        .collect()
}

/// `validate_properties_and_return_model(cls, collect_all_errors=True)` over the
/// resource's (non-None) properties.
pub fn validate_properties(
    logical_id: &str,
    props: &Map<String, Value>,
    model: &'static [Field],
) -> TResult<Map<String, Value>> {
    let present: Map<String, Value> = props
        .iter()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    match validate(&Value::Object(present), &Ty::Model(model), &mut Vec::new()) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => unreachable!("a model validates to a dict"),
        Err(errors) => {
            Err(Cause::invalid_resource(logical_id, &format_all_errors(&errors).join(" ")).into())
        }
    }
}

/// `.dict(exclude_none=True)` of a validated (sub)model value.
pub fn exclude_none(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(
            m.iter()
                .filter(|(_, x)| !x.is_null())
                .map(|(k, x)| (k.clone(), exclude_none(x)))
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(exclude_none).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    static INNER: &[Field] = &[req("A", DICT_OR_INT), opt("B", Ty::Lit(&["X", "Y"]))];
    static OUTER: &[Field] = &[
        req("In", Ty::Model(INNER)),
        opt("L", DICT_OR_LIST_OF_DICT_OR_STR),
    ];

    #[test]
    fn formats_like_sam() {
        let e = validate_properties(
            "R",
            json!({"In": {"A": "x", "B": "Z", "C": 1}, "L": 5})
                .as_object()
                .unwrap(),
            OUTER,
        )
        .unwrap_err();
        let msg = format!("{e:?}");
        assert!(msg.contains("Property 'In.A' value must be dictionary or integer."));
        assert!(msg.contains("Property 'In.B' unexpected value; permitted: 'x', 'y'."));
        assert!(msg.contains("Property 'In.C' is an invalid property."));
        assert!(msg.contains("Property 'L' value must be dictionary or list."));
    }

    #[test]
    fn coerces() {
        let m = validate_properties(
            "R",
            json!({"In": {"A": "5"}, "L": [1]}).as_object().unwrap(),
            OUTER,
        )
        .unwrap();
        assert_eq!(
            Value::Object(m),
            json!({"In": {"A": 5, "B": null}, "L": ["1"]})
        );
    }
}
