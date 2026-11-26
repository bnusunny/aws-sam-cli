//! Python formatting and path helpers the hook's messages and paths depend on: `repr()` /
//! `str()` of JSON-loaded values, `os.path.normpath`, `pathlib` joins.

use serde_json::Value;

/// Python `repr(str)`: single quotes unless the text holds `'` and no `"`.
pub(crate) fn repr_str(s: &str) -> String {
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
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            // shortcut: Python escapes every non-printable code point (`str.isprintable`);
            // this escapes the C0/C1 controls and DEL only.
            c if (c as u32) < 0x20 || (0x7f..0xa0).contains(&(c as u32)) => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Python `repr()` of the object `json.loads` produced for `v`.
pub(crate) fn repr_value(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => {
            if n.is_f64() {
                let f = n.as_f64().unwrap_or(f64::NAN);
                if f.is_nan() {
                    "nan".into()
                } else if f.is_infinite() {
                    if f > 0.0 { "inf" } else { "-inf" }.into()
                } else {
                    sam_template::pyjson::float_repr(f)
                }
            } else {
                sam_template::pyjson::number_repr(n)
            }
        }
        Value::String(s) => repr_str(s),
        Value::Array(a) => {
            let items: Vec<String> = a.iter().map(repr_value).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(m) => {
            let items: Vec<String> = m
                .iter()
                .map(|(k, v)| format!("{}: {}", repr_str(k), repr_value(v)))
                .collect();
            format!("{{{}}}", items.join(", "))
        }
    }
}

/// Python `str()` of a JSON-loaded value (strings unquoted, everything else `repr`).
pub(crate) fn str_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => repr_value(other),
    }
}

/// Python `str(v)` of an optional value (`None` when absent).
pub(crate) fn str_opt(v: Option<&Value>) -> String {
    v.map_or_else(|| "None".to_string(), str_value)
}

/// `type(v)` as Python prints it (`<class 'dict'>`).
pub(crate) fn type_repr(v: &Value) -> &'static str {
    match v {
        Value::Null => "<class 'NoneType'>",
        Value::Bool(_) => "<class 'bool'>",
        Value::Number(n) if n.is_f64() => "<class 'float'>",
        Value::Number(_) => "<class 'int'>",
        Value::String(_) => "<class 'str'>",
        Value::Array(_) => "<class 'list'>",
        Value::Object(_) => "<class 'dict'>",
    }
}

/// Python truthiness of a JSON-loaded value.
pub(crate) fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

/// Python truthiness of an optional value (`None` when absent).
pub(crate) fn truthy_opt(v: Option<&Value>) -> bool {
    v.is_some_and(truthy)
}

/// `os.path.isabs` (POSIX).
pub(crate) fn isabs(p: &str) -> bool {
    p.starts_with('/')
}

/// `os.path.normpath` (POSIX).
pub(crate) fn normpath(p: &str) -> String {
    if p.is_empty() {
        return ".".into();
    }
    let initial_slashes = if p.starts_with("//") && !p.starts_with("///") {
        2
    } else if p.starts_with('/') {
        1
    } else {
        0
    };
    let mut comps: Vec<&str> = Vec::new();
    for comp in p.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".." || (initial_slashes == 0 && comps.is_empty()) || comps.last() == Some(&"..")
        {
            comps.push(comp);
        } else if !comps.is_empty() {
            comps.pop();
        }
    }
    let mut out = "/".repeat(initial_slashes);
    out.push_str(&comps.join("/"));
    if out.is_empty() {
        ".".into()
    } else {
        out
    }
}

/// `os.path.join(a, b)` (POSIX).
pub(crate) fn os_join(a: &str, b: &str) -> String {
    if isabs(b) {
        b.to_string()
    } else if a.is_empty() || a.ends_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}

/// `str(pathlib.Path(a).joinpath(b))` (POSIX): joins, then drops empty and `.` parts and
/// any trailing slash (no `..` collapsing).
pub(crate) fn pathlib_join(a: &str, b: &str) -> String {
    pathlib_str(&os_join(a, b))
}

/// `str(pathlib.PurePosixPath(p))`.
pub(crate) fn pathlib_str(p: &str) -> String {
    let root = if p.starts_with("//") && !p.starts_with("///") {
        "//"
    } else if p.starts_with('/') {
        "/"
    } else {
        ""
    };
    let parts: Vec<&str> = p
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    let joined = format!("{root}{}", parts.join("/"));
    if joined.is_empty() {
        ".".into()
    } else {
        joined
    }
}

/// `str(PurePath(p).relative_to(base))`; `None` when `p` is not under `base` (upstream
/// raises `ValueError`).
pub(crate) fn pathlib_relative_to(p: &str, base: &str) -> Option<String> {
    let p = pathlib_str(p);
    let base = pathlib_str(base);
    let split = |s: &str| -> Vec<String> {
        let mut v = Vec::new();
        if s.starts_with('/') {
            v.push("/".to_string());
        }
        v.extend(
            s.split('/')
                .filter(|c| !c.is_empty() && *c != ".")
                .map(str::to_string),
        );
        v
    };
    let pp = split(&p);
    let bp = split(&base);
    if bp.len() > pp.len() || pp[..bp.len()] != bp[..] {
        return None;
    }
    let rest = pp[bp.len()..].join("/");
    Some(if rest.is_empty() { ".".into() } else { rest })
}

/// `PureWindowsPath(path).as_posix()` (`convert_path_to_unix_path`).
pub(crate) fn convert_path_to_unix_path(path: &str) -> String {
    path.replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn repr_matches_python() {
        assert_eq!(repr_str("abc"), "'abc'");
        assert_eq!(repr_str("a'b"), "\"a'b\"");
        assert_eq!(repr_str("a'b\"c"), "'a\\'b\"c'");
        assert_eq!(
            repr_value(&json!({"a": [1, 1.5, null, true, "x"]})),
            "{'a': [1, 1.5, None, True, 'x']}"
        );
    }

    #[test]
    fn normpath_matches_python() {
        assert_eq!(normpath("/a/b/../c/./d/"), "/a/c/d");
        assert_eq!(normpath("a/../../b"), "../b");
        assert_eq!(normpath("/../a"), "/a");
        assert_eq!(normpath("//a//b"), "//a/b");
        assert_eq!(normpath(""), ".");
    }

    #[test]
    fn pathlib_join_matches_python() {
        assert_eq!(pathlib_join("/a/b", "./x//y/"), "/a/b/x/y");
        assert_eq!(pathlib_join("/a/b", "../x"), "/a/b/../x");
        assert_eq!(pathlib_join("/a/b", "/abs"), "/abs");
        assert_eq!(pathlib_join("/a/b", ""), "/a/b");
        assert_eq!(
            pathlib_relative_to("/a/b/c/d.py", "/a/b").as_deref(),
            Some("c/d.py")
        );
        assert_eq!(pathlib_relative_to("/x/d.py", "/a/b"), None);
    }
}
