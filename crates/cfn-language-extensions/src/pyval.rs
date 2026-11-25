//! The Python built-ins upstream applies to template values (`str()`, `repr()`,
//! `bool()`, `int(str)`, `str.strip()`), so text built from a value matches byte for byte.

use serde_json::{Number, Value};

use sam_template::pyjson;

use crate::error::{Error, Result};

/// `type(v).__name__`.
pub fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Fails like Python when `v` is used as a dict key or set member.
pub fn check_hashable(v: &Value) -> Result<()> {
    match v {
        Value::Array(_) | Value::Object(_) => Err(Error::unhashable(type_name(v))),
        _ => Ok(()),
    }
}

fn number(n: &Number) -> String {
    pyjson::number_repr(n)
}

/// `str(v)`.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

/// `repr(v)`.
pub fn py_repr(v: &Value) -> String {
    let mut out = String::new();
    write_repr(&mut out, v);
    out
}

fn write_repr(out: &mut String, v: &Value) {
    match v {
        Value::Null => out.push_str("None"),
        Value::Bool(true) => out.push_str("True"),
        Value::Bool(false) => out.push_str("False"),
        Value::Number(n) => out.push_str(&number(n)),
        Value::String(s) => out.push_str(&str_repr(s)),
        Value::Array(a) => {
            out.push('[');
            for (i, item) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_repr(out, item);
            }
            out.push(']');
        }
        Value::Object(m) => {
            out.push('{');
            for (i, (k, item)) in m.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&str_repr(k));
                out.push_str(": ");
                write_repr(out, item);
            }
            out.push('}');
        }
    }
}

/// `repr(s)` for a `str`.
pub fn str_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c if !is_printable(c) => {
                let n = c as u32;
                if n <= 0xff {
                    out.push_str(&format!("\\x{n:02x}"));
                } else if n <= 0xffff {
                    out.push_str(&format!("\\u{n:04x}"));
                } else {
                    out.push_str(&format!("\\U{n:08x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// An approximation of `str.isprintable()` for one character: controls, separators other
/// than ASCII space, surrogates/private-use and the format characters Python escapes.
fn is_printable(c: char) -> bool {
    if c == ' ' {
        return true;
    }
    let n = c as u32;
    if c.is_control() || c.is_whitespace() {
        return false;
    }
    !matches!(n,
        0xad | 0x600..=0x605 | 0x61c | 0x6dd | 0x70f | 0x180e | 0x200b..=0x200f
        | 0x2028..=0x202e | 0x2060..=0x2064 | 0x2066..=0x206f | 0xfeff | 0xfff9..=0xfffb
        | 0xe000..=0xf8ff | 0xf0000..=0x10ffff)
}

/// `bool(v)`.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `IntrinsicFunctionResolver.to_boolean`.
pub fn to_boolean(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::String(s) => match s.to_lowercase().as_str() {
            "true" => true,
            "false" => false,
            _ => !s.is_empty(),
        },
        other => truthy(other),
    }
}

/// `str.isspace()` for one character.
pub fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

/// `s.strip()`.
pub fn strip(s: &str) -> &str {
    s.trim_matches(is_py_space)
}

/// `[item.strip() for item in s.split(",")]`.
pub fn split_commas(s: &str) -> Vec<Value> {
    s.split(',')
        .map(|p| Value::String(strip(p).to_string()))
        .collect()
}

/// `int(s)` for a `str`: surrounding whitespace, an optional sign, ASCII
/// decimal digits with single underscores between them (shortcut: ASCII digits only;
/// Python also accepts other Unicode `Nd` digits). `None` is `ValueError`.
/// Values past `i128` saturate (they are only compared against list lengths).
pub fn parse_int(s: &str) -> Option<i128> {
    let t = strip(s);
    let (neg, digits) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    if digits.is_empty() || digits.starts_with('_') || digits.ends_with('_') {
        return None;
    }
    let mut acc: i128 = 0;
    let mut prev_us = false;
    for c in digits.chars() {
        if c == '_' {
            if prev_us {
                return None;
            }
            prev_us = true;
            continue;
        }
        prev_us = false;
        let d = c.to_digit(10)?;
        acc = acc.saturating_mul(10).saturating_add(i128::from(d));
    }
    Some(if neg { -acc } else { acc })
}

/// `isinstance(v, int)` (bools included) as an integer.
pub fn as_py_int(v: &Value) -> Option<i128> {
    match v {
        Value::Bool(b) => Some(i128::from(*b)),
        Value::Number(n) if !n.is_f64() => n
            .as_i64()
            .map(i128::from)
            .or_else(|| n.as_u64().map(i128::from)),
        _ => None,
    }
}

/// The single key of a one-key mapping.
pub fn single_key(v: &Value) -> Option<(&str, &Value)> {
    match v {
        Value::Object(m) if m.len() == 1 => m.iter().next().map(|(k, v)| (k.as_str(), v)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn repr_matches_python() {
        assert_eq!(
            py_str(&json!({"a": [true, null, 1.0, 2, "x'y"], "b": "it's \"q\""})),
            r#"{'a': [True, None, 1.0, 2, "x'y"], 'b': 'it\'s "q"'}"#
        );
        assert_eq!(py_str(&json!("plain")), "plain");
        assert_eq!(str_repr("tab\there\u{7f}é"), "'tab\\there\\x7fé'");
    }

    #[test]
    fn int_parsing_matches_python() {
        assert_eq!(parse_int(" -1_0 "), Some(-10));
        assert_eq!(parse_int("+3"), Some(3));
        assert_eq!(parse_int("1__0"), None);
        assert_eq!(parse_int("1.0"), None);
        assert_eq!(parse_int(""), None);
    }

    #[test]
    fn booleans() {
        assert!(to_boolean(&json!("TRUE")));
        assert!(!to_boolean(&json!("False")));
        assert!(to_boolean(&json!("no")));
        assert!(!to_boolean(&json!(0)));
        assert!(!to_boolean(&json!([])));
    }
}
