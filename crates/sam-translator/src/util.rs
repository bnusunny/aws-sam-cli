//! Small helpers shared by the translator modules.

use serde_json::{Map, Value};

/// Python truthiness (`if value:`).
pub fn truthy(v: &Value) -> bool {
    sam_template::logical_id::is_truthy(v)
}

/// Python truthiness of an optional value (`None` is falsy).
pub fn truthy_opt(v: Option<&Value>) -> bool {
    v.is_some_and(truthy)
}

/// `dict.get(key)` on a value that may not be a dict.
pub fn get<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    v.as_object().and_then(|m| m.get(key))
}

/// An object value from a map.
pub fn obj(m: Map<String, Value>) -> Value {
    Value::Object(m)
}
