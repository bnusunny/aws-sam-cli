//! samcli's custom click types (`samcli/cli/types.py`) for the options the ported commands
//! read: `CfnParameterOverridesType`, `CfnTags`, `CfnMetadataType`, `ImageRepositoriesType`,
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
/// `self.fail` message.
///
/// shortcut: `file://` references (YAML/TOML/JSON parameter files) are not read yet; they
/// fail with a clear message. Port `FILE_MANAGER_MAPPER` when a user needs them.
pub fn parameter_overrides(v: &Value) -> Result<IndexMap<String, String>, String> {
    let mut params: IndexMap<String, String> = IndexMap::new();
    for item in items(v) {
        match item {
            Value::String(s) if s.starts_with("file://") => {
                return Err(format!(
                    "{s}: file:// parameter files are not supported by sam-rs yet"
                ));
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
}
