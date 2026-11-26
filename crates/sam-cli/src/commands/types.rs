//! samcli's custom click types (`samcli/cli/types.py`) for the options the ported commands
//! read: `CfnParameterOverridesType`, `CfnTags`, `CfnMetadataType`,
//! `SigningProfilesOptionType`. A value arrives either as the token list of a greedy option
//! (command line) or as whatever samconfig held (usually one string).

use std::collections::BTreeMap;
use std::sync::OnceLock;

use indexmap::IndexMap;
use regex::Regex;
use serde_json::Value;

/// `_generate_match_regex(match_pattern, delim)`.
fn match_regex(pattern: &str, delim: Option<char>) -> String {
    let mut r = format!(r#"("(?:\\{pattern}|[^"\\]+)*"|'(?:\\{pattern}|[^'\\]+)*'"#);
    match delim {
        Some(d) => r.push_str(&format!(r#"|(?:\\{pattern}|[^{d}"\\]+)+)"#)),
        None => r.push(')'),
    }
    r
}

/// `_unquote_wrapped_quotes`.
pub fn unquote(value: &str) -> String {
    let b = value.as_bytes();
    let v = if b.len() >= 2 && b[0] == b[b.len() - 1] && (b[0] == b'"' || b[0] == b'\'') {
        &value[1..value.len() - 1]
    } else if b.len() == 1 && (b[0] == b'"' || b[0] == b'\'') {
        // Python's `value[0] == value[-1]` holds for one quote char: `value[1:-1]` is empty.
        ""
    } else {
        value
    };
    v.replace("\\ ", " ")
        .replace("\\\"", "\"")
        .replace("\\'", "'")
}

/// Flattens a samconfig/CLI value into its string items (`_flatten_list`, plus click's
/// tuple for greedy options).
fn items(v: &Value) -> Vec<Value> {
    match v {
        Value::Array(a) => a.iter().flat_map(items).collect(),
        Value::Null => Vec::new(),
        other => vec![other.clone()],
    }
}

const KEY: &str = r#"([A-Za-z0-9"']+)"#;

fn overrides_patterns() -> &'static [Regex; 2] {
    static P: OnceLock<[Regex; 2]> = OnceLock::new();
    P.get_or_init(|| {
        let value = match_regex(".", Some(' '));
        [
            Regex::new(&format!("(?:ParameterKey={KEY},ParameterValue={value})"))
                .expect("static regex"),
            Regex::new(&format!("(?:(?: ){KEY}={value})")).expect("static regex"),
        ]
    })
}

const OVERRIDES_EXAMPLES: &str = "'ParameterKey=KeyPairName,ParameterValue=MyKey ParameterKey=InstanceType,ParameterValue=t1.micro', 'KeyPairName=MyKey InstanceType=t1.micro', or 'file://MyParams.yaml'";

/// `CfnParameterOverridesType.convert`, in insertion order. `Err` is click's
/// `self.fail` message. `file://<path>` reads a TOML or YAML parameter file (a relative path
/// is taken from the current directory, or from the including file's directory), whose
/// mappings may `$include` further files.
pub fn parameter_overrides(v: &Value) -> Result<IndexMap<String, String>, String> {
    convert_overrides(v, &mut Vec::new(), None)
}

fn convert_overrides(
    v: &Value,
    seen: &mut Vec<std::path::PathBuf>,
    current: Option<&std::path::Path>,
) -> Result<IndexMap<String, String>, String> {
    let mut params: IndexMap<String, String> = IndexMap::new();
    if matches!(v, Value::Object(m) if m.is_empty()) {
        return Ok(params);
    }
    for item in items(v) {
        match item {
            Value::String(s) if s.starts_with("file://") => {
                let mut path = std::path::PathBuf::from(&s[7..]);
                if let (false, Some(cur)) = (path.is_absolute(), current) {
                    path = cur.parent().unwrap_or(cur).join(path);
                }
                // `Path.resolve()` (non-strict): symlinks resolved when the file exists.
                let path = path
                    .canonicalize()
                    .unwrap_or_else(|_| super::common::abspath(&path));
                if !path.is_file() {
                    return Err(format!("{s} was not found or is a directory"));
                }
                let Some(doc) = sam_common::samconfig::read_parameter_file(&path) else {
                    return Err(format!("{s} uses an unsupported extension"));
                };
                if seen.contains(&path) {
                    return Err(format!(
                        "Infinite recursion detected in file references: {}",
                        path.display()
                    ));
                }
                let doc = doc.map_err(|e| e.to_string())?;
                seen.push(path.clone());
                let nested = convert_overrides(&doc, seen, Some(&path));
                seen.pop();
                params.extend(nested?);
            }
            Value::String(s) if s.is_empty() => {}
            Value::String(s) => {
                let normalized = format!(" {}", s.trim());
                let mut matched = false;
                for re in overrides_patterns() {
                    let mut any = false;
                    for c in re.captures_iter(&normalized) {
                        any = true;
                        params.insert(c[1].to_owned(), c[2].to_owned());
                    }
                    if any {
                        matched = true;
                        break;
                    }
                }
                if !matched {
                    return Err(format!(
                        "{s} is not a valid format. It must look something like {OVERRIDES_EXAMPLES}"
                    ));
                }
            }
            Value::Object(m) => {
                for (k, v) in m {
                    if k == "$include" && !v.is_null() {
                        if !matches!(v, Value::String(_) | Value::Array(_)) {
                            return Err(format!(
                                "$include must be a string or list of strings, got {}",
                                py_type_name(&v)
                            ));
                        }
                        params.extend(convert_overrides(&v, seen, current)?);
                        continue;
                    }
                    let s = match v {
                        Value::Null => String::new(),
                        Value::Array(a) => a
                            .iter()
                            .filter(|x| !x.is_null() && x.as_str() != Some(""))
                            .map(|x| py_str(x).trim().to_owned())
                            .collect::<Vec<_>>()
                            .join(","),
                        other => py_str(&other),
                    };
                    params.insert(k, s);
                }
            }
            other => {
                return Err(format!(
                    "{} is invalid in a way the code doesn't expect",
                    py_str(&other)
                ))
            }
        }
    }
    Ok(params
        .into_iter()
        .map(|(k, v)| (unquote(&k), unquote(&v)))
        .collect())
}

/// Python `type(v).__name__` of a loaded TOML / YAML value.
fn py_type_name(v: &Value) -> &'static str {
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

/// Python `str()` of a scalar samconfig value.
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Null => "None".into(),
        other => other.to_string(),
    }
}

fn tag_pattern() -> &'static Regex {
    static P: OnceLock<Regex> = OnceLock::new();
    P.get_or_init(|| {
        let tag = match_regex(r#"[A-Za-z0-9\"_:\.\/\+-\@=]"#, Some(' '));
        Regex::new(&format!("{tag}={tag}")).expect("static regex")
    })
}

/// `CfnTags.convert` (single value per key), in insertion order.
///
/// `_standard_key_value_parser` (exactly one `=`: the value keeps its spaces), then
/// `_space_separated_key_value_parser` (`k=v k2=v2`), then the regex grammar.
///
/// shortcut: the quoted-with-spaces stage of `_parse_key_value_pair` is reduced to its
/// regex fallback (`{tag}={tag}`).
pub fn tags(v: &Value) -> Result<IndexMap<String, String>, String> {
    let mut out = IndexMap::new();
    let standard = |s: &str| -> Option<(String, String)> {
        (s.matches('=').count() == 1)
            .then(|| s.split_once('='))
            .flatten()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
    };
    for item in items(v) {
        let s = py_str(&item);
        if s.is_empty() {
            continue;
        }
        let simple: Option<Vec<(String, String)>> = match standard(&s) {
            Some(kv) => Some(vec![kv]),
            None => s.split(' ').map(standard).collect(),
        };
        if let Some(kvs) = simple {
            for (k, v) in kvs {
                out.insert(unquote(&k), unquote(&v));
            }
            continue;
        }
        let mut any = false;
        for c in tag_pattern().captures_iter(&s) {
            any = true;
            out.insert(unquote(&c[1]), unquote(&c[2]));
        }
        if !any {
            return Err(format!(
                "('{s}',) is not in valid format. It must look something like 'KeyName1=string KeyName2=string'"
            ));
        }
    }
    Ok(out)
}

/// A greedy list option (`--capabilities`, `--notification-arns`): CLI tokens, or a
/// samconfig string split on whitespace. `None` when unset.
pub fn string_list(v: &Value) -> Option<Vec<String>> {
    let out: Vec<String> = items(v)
        .iter()
        .flat_map(|x| {
            py_str(x)
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect();
    (!v.is_null()).then_some(out)
}

/// `CfnMetadataType`: `k=v,k2=v2` or a JSON object.
pub fn metadata(v: &Value) -> Result<Option<BTreeMap<String, String>>, String> {
    let s = match v {
        Value::Null => return Ok(None),
        Value::Object(m) => {
            return Ok(Some(
                m.iter().map(|(k, v)| (k.clone(), py_str(v))).collect(),
            ))
        }
        other => py_str(other),
    };
    if s.is_empty() {
        return Ok(None);
    }
    if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&s) {
        return Ok(Some(
            m.iter().map(|(k, v)| (k.clone(), py_str(v))).collect(),
        ));
    }
    let mut out = BTreeMap::new();
    for pair in s.split(',') {
        match pair.split_once('=') {
            Some((k, v)) if !k.is_empty() => {
                out.insert(k.to_owned(), v.to_owned());
            }
            _ => {
                return Err(format!(
                    "{s} is not a valid format. It must look something like 'Key1=Value1,Key2=Value2' or '{{\"Key1\": \"Value1\", \"Key2\": \"Value2\"}}'"
                ))
            }
        }
    }
    Ok(Some(out))
}

/// `ImageRepositoriesType`: `FunctionId=uri` items.
pub fn image_repositories(v: &Value) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    for item in items(v) {
        let s = py_str(&item);
        for tok in s.split_whitespace() {
            match tok.split_once('=') {
                Some((k, v)) => {
                    out.insert(k.to_owned(), v.to_owned());
                }
                None => {
                    return Err(format!(
                        "{tok} is not a valid format. It must look something like 'Function1=ImageRepositoryURI1'"
                    ))
                }
            }
        }
    }
    Ok(out)
}

/// Python's `repr` of a tuple of strings (`('a',)`, `('a', 'b')`), as click shows the
/// value of a greedy option in an error.
fn py_tuple_repr(items: &[String]) -> String {
    let one = |s: &str| {
        let q = if s.contains('\'') && !s.contains('"') {
            '"'
        } else {
            '\''
        };
        let mut out = String::from(q);
        for c in s.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\t' => out.push_str("\\t"),
                '\r' => out.push_str("\\r"),
                c if c == q => {
                    out.push('\\');
                    out.push(c);
                }
                c => out.push(c),
            }
        }
        out.push(q);
        out
    };
    let parts: Vec<String> = items.iter().map(|s| one(s)).collect();
    match parts.len() {
        1 => format!("({},)", parts[0]),
        _ => format!("({})", parts.join(", ")),
    }
}

fn signing_pattern() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?: )([A-Za-z0-9"]+)=("(?:\\.|[^"\\]+)*"|(?:\\.|[^ "\\]+)+)"#)
            .expect("static regex")
    })
}

/// `SigningProfilesOptionType.convert`: `FunctionOrLayer=ProfileName[:ProfileOwner]` items
/// (several per string, space separated; values may be double-quoted) -> logical id ->
/// profile, in the order given (a repeated id keeps its first position, the last value).
/// Reusable for `sam deploy --guided` (samconfig `signing_profiles`, command line tokens).
/// `Err` is click's `BadParameter` message.
pub fn signing_profiles(v: &Value) -> Result<sam_deploy::uploaders::SigningProfiles, String> {
    let mut out = sam_deploy::uploaders::SigningProfiles::new();
    // The `{}` default (or an already-converted mapping): nothing to sign.
    let vals: Vec<String> = match v {
        Value::Object(_) | Value::Null => return Ok(out),
        other => items(other).iter().map(py_str).collect(),
    };
    if vals.len() == 1 && vals[0].is_empty() {
        return Ok(out);
    }
    for val in &vals {
        let normalized = format!(" {}", val.trim());
        let mut any = false;
        for c in signing_pattern().captures_iter(&normalized) {
            any = true;
            let value = unquote(&c[2]);
            let (name, owner) = match value.matches(':').count() {
                0 => (value.clone(), String::new()),
                1 => {
                    let (n, o) = value.split_once(':').unwrap_or((&value, ""));
                    (n.to_owned(), o.to_owned())
                }
                _ => (String::new(), String::new()),
            };
            if name.is_empty() {
                return Err("Signer profile option has invalid format, it should look like this MyFunction=MySigningProfile or MyFunction=MySigningProfile:MySigningProfileOwner".into());
            }
            out.insert(
                unquote(&c[1]),
                sam_deploy::uploaders::SigningProfile {
                    profile_name: name,
                    profile_owner: (!owner.is_empty()).then_some(owner),
                },
            );
        }
        if !any {
            return Err(format!(
                "{} is not a valid code sign config, it should look like this 'MyFunction=SigningProfile'",
                py_tuple_repr(&vals)
            ));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn overrides_accept_both_grammars_and_quotes() {
        let v = json!(["A=1", "B='x y'", "ParameterKey=C,ParameterValue=3"]);
        let p = parameter_overrides(&v).unwrap();
        assert_eq!(
            p.into_iter().collect::<Vec<_>>(),
            vec![
                ("A".into(), "1".into()),
                ("B".into(), "x y".into()),
                ("C".into(), "3".into())
            ]
        );
        let s = parameter_overrides(&json!("A=1 B=\"two words\"")).unwrap();
        assert_eq!(s["B"], "two words");
        assert!(parameter_overrides(&json!("=")).is_err());
        assert!(parameter_overrides(&json!({})).unwrap().is_empty());
    }

    #[test]
    fn tags_and_lists() {
        let t = tags(&json!("a=1 b=c:d")).unwrap();
        assert_eq!(t["b"], "c:d");
        assert_eq!(
            string_list(&json!("CAPABILITY_IAM CAPABILITY_NAMED_IAM")).unwrap(),
            vec!["CAPABILITY_IAM", "CAPABILITY_NAMED_IAM"]
        );
        assert_eq!(string_list(&Value::Null), None);
        assert_eq!(metadata(&json!("a=1,b=2")).unwrap().unwrap()["b"], "2");
    }

    #[test]
    fn signing_profiles_parse_like_upstream() {
        let p = signing_profiles(&json!(["Fn=Prof", "Layer=\"LP:111122223333\" B=X"])).unwrap();
        assert_eq!(p.keys().collect::<Vec<_>>(), vec!["Fn", "Layer", "B"]);
        assert_eq!(p["Fn"].profile_owner, None);
        assert_eq!(p["Layer"].profile_name, "LP");
        assert_eq!(p["Layer"].profile_owner.as_deref(), Some("111122223333"));
        assert!(signing_profiles(&json!({})).unwrap().is_empty());
        assert!(signing_profiles(&json!("")).unwrap().is_empty());
        assert_eq!(
            signing_profiles(&json!(["Fn"])).unwrap_err(),
            "('Fn',) is not a valid code sign config, it should look like this 'MyFunction=SigningProfile'"
        );
        assert!(signing_profiles(&json!("Fn=a:b:c"))
            .unwrap_err()
            .starts_with("Signer profile option has invalid format"));
        assert!(signing_profiles(&json!("Fn=:owner")).is_err());
        assert_eq!(py_tuple_repr(&["a'b".into(), "c".into()]), "(\"a'b\", 'c')");
    }
}
