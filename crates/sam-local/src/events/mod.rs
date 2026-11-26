//! Sample event payloads for `sam local generate-event` (upstream
//! `samcli/lib/generated_sample_events/events.py` and its `event-mapping.json` /
//! `events/**` data, copied under `data/events/`).
//!
//! [`generate_event`] reproduces upstream's pipeline step for step, because each step leaves
//! a mark on the output bytes:
//!
//! 1. every tag's click option value (`--account-id` arrives as `account_id`, `--restApiId`
//!    as `restapiid`: click lowercases parameter names) or its default;
//! 2. `dict` tags whose name is already a click name are swapped for a placeholder;
//! 3. `transform`: each tag is looked up by its *mapping* name (so hyphenated and camelCase
//!    tags always get their default), encoded (`url`, `base64`) and hashed (`md5`), and its
//!    `children` computed from the parent's value;
//! 4. the template is loaded and re-dumped as `json.dumps(indent=2)` (ASCII-escaped);
//! 5. chevron renders it: `{{{x}}}` / `{{&x}}` raw, `{{x}}` HTML-escaped, a missing key empty;
//! 6. the result is parsed again, placeholders become the parsed dict option, and the event is
//!    `json.dumps(indent=2)` of that.

mod files;
mod mustache;

use std::collections::HashMap;
use std::sync::OnceLock;

use md5::{Digest, Md5};
use serde_json::{Map, Value};

use base64::Engine as _;
use sam_template::pyjson::{self, DumpOptions};

const MAPPING_TEXT: &str = include_str!("../../data/events/event-mapping.json");

fn mapping() -> &'static Map<String, Value> {
    static MAPPING: OnceLock<Map<String, Value>> = OnceLock::new();
    MAPPING.get_or_init(|| serde_json::from_str(MAPPING_TEXT).expect("event-mapping.json parses"))
}

/// One `--<name>` option of an event command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventOption {
    /// The mapping's tag name; the option is `--<name>` exactly (case kept).
    pub name: String,
    pub default: String,
}

impl EventOption {
    /// click's parameter name for `--<name>` (`account_id`, `restapiid`).
    pub fn click_name(&self) -> String {
        click_name(&self.name)
    }
}

/// click's parameter name derived from an option name: dashes to underscores, lowercased.
pub fn click_name(tag: &str) -> String {
    tag.replace('-', "_").to_lowercase()
}

/// Service names in mapping order (upstream `list_commands` sorts them for help).
pub fn services() -> Vec<&'static str> {
    mapping().keys().map(String::as_str).collect()
}

fn event_def(service: &str, event: &str) -> Option<&'static Map<String, Value>> {
    mapping().get(service)?.get(event)?.as_object()
}

/// Event names of `service` in mapping order, `None` for an unknown service.
pub fn events(service: &str) -> Option<Vec<&'static str>> {
    let svc = mapping().get(service)?.as_object()?;
    Some(svc.keys().map(String::as_str).collect())
}

/// The event's `help` text.
pub fn event_help(service: &str, event: &str) -> Option<&'static str> {
    event_def(service, event)?.get("help")?.as_str()
}

/// The event's options in mapping order, `None` for an unknown service or event.
pub fn options(service: &str, event: &str) -> Option<Vec<EventOption>> {
    let tags = event_def(service, event)?.get("tags")?.as_object()?;
    Some(
        tags.iter()
            .map(|(name, props)| EventOption {
                name: name.clone(),
                default: default_of(props),
            })
            .collect(),
    )
}

fn default_of(props: &Value) -> String {
    match props.get("default") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// Why an event could not be generated.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EventError {
    #[error("unknown service {0}")]
    UnknownService(String),
    #[error("unknown event {0} {1}")]
    UnknownEvent(String, String),
    /// The substituted template is not JSON any more (upstream: an uncaught
    /// `JSONDecodeError` from `json.loads(rendered)`).
    #[error("{0}")]
    JsonDecode(String),
}

/// The event JSON upstream's `Events.generate_event` returns (no trailing newline).
///
/// `given` holds option values by click parameter name ([`click_name`]) as the command line
/// set them; options not in it take their defaults, as click passes them.
pub fn generate_event(
    service: &str,
    event: &str,
    given: &HashMap<String, String>,
) -> Result<String, EventError> {
    if !mapping().contains_key(service) {
        return Err(EventError::UnknownService(service.into()));
    }
    let def = event_def(service, event)
        .ok_or_else(|| EventError::UnknownEvent(service.into(), event.into()))?;
    let empty = Map::new();
    let tags = def.get("tags").and_then(Value::as_object).unwrap_or(&empty);
    let file = def.get("filename").and_then(Value::as_str).unwrap_or("");

    // click kwargs: every option, given or default.
    let mut values: HashMap<String, String> = HashMap::new();
    for (name, props) in tags {
        let key = click_name(name);
        let v = given
            .get(&key)
            .cloned()
            .unwrap_or_else(|| default_of(props));
        values.insert(key, v);
    }

    // `dict` tags: remember the raw value, render a placeholder.
    let mut dict_values: Vec<(String, String)> = Vec::new();
    for (name, props) in tags {
        if props.get("type").and_then(Value::as_str) == Some("dict") {
            if let Some(v) = values.get(name).cloned() {
                dict_values.push((name.clone(), v));
                values.insert(name.clone(), placeholder(name));
            }
        }
    }

    // `transform`.
    for (name, props) in tags {
        let val = values.get(name).cloned();
        values.insert(name.clone(), transform_val(props, val.as_deref()));
        if let Some(children) = props.get("children").and_then(Value::as_object) {
            for (child, child_props) in children {
                values.insert(child.clone(), transform_val(child_props, val.as_deref()));
            }
        }
    }

    let text = files::FILES
        .iter()
        .find(|(s, f, _)| *s == service && *f == file)
        .map(|(_, _, t)| *t)
        .expect("every mapped template is embedded");
    let data: Value = serde_json::from_str(text).expect("upstream template parses");
    let template = pyjson::dumps(&data, &DumpOptions::indented(2));
    let rendered = mustache::render(&template, &values);
    let mut out: Value =
        serde_json::from_str(&rendered).map_err(|e| EventError::JsonDecode(e.to_string()))?;

    if let Value::Object(obj) = &mut out {
        // `{k.lower(): k}`: a later key wins for keys equal up to case.
        let mut key_map: HashMap<String, String> = HashMap::new();
        for k in obj.keys() {
            key_map.insert(k.to_lowercase(), k.clone());
        }
        for (name, original) in &dict_values {
            let Some(key) = key_map.get(&name.to_lowercase()) else {
                continue;
            };
            if obj.get(key).and_then(Value::as_str) == Some(placeholder(name).as_str()) {
                let v = serde_json::from_str::<Value>(original)
                    .unwrap_or_else(|_| Value::String(original.clone()));
                obj.insert(key.clone(), v);
            }
        }
    }
    Ok(pyjson::dumps(&out, &DumpOptions::indented(2)))
}

fn placeholder(name: &str) -> String {
    format!("__DICT_PLACEHOLDER_{name}__")
}

/// upstream `Events.transform_val`.
fn transform_val(props: &Value, val: Option<&str>) -> String {
    let mut v = match val {
        Some(v) => v.to_owned(),
        None => default_of(props),
    };
    if let Some(enc) = props.get("encoding").and_then(Value::as_str) {
        v = encode(enc, &v);
    }
    if let Some(h) = props.get("hashing").and_then(Value::as_str) {
        // Upstream raises for any other scheme; the mapping only uses md5.
        if h == "md5" {
            v = md5_hex(&v);
        }
    }
    v
}

/// upstream `Events.encode`: `url` is `urllib.parse.quote(val)` (safe `/`), `base64` is
/// standard base64 of the UTF-8 bytes; any other scheme leaves the value alone.
pub fn encode(scheme: &str, val: &str) -> String {
    match scheme {
        "url" => url_quote(val),
        "base64" => base64::engine::general_purpose::STANDARD.encode(val.as_bytes()),
        _ => val.to_owned(),
    }
}

fn url_quote(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    for b in val.bytes() {
        if b.is_ascii_alphanumeric() || b"_.-~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// upstream `str_checksum`: hex MD5 of the UTF-8 bytes.
fn md5_hex(s: &str) -> String {
    let digest = Md5::digest(s.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_table_matches_data_dir() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("data/events/events");
        let mut on_disk = Vec::new();
        for svc in std::fs::read_dir(&root).unwrap().flatten() {
            for f in std::fs::read_dir(svc.path()).unwrap().flatten() {
                let name = f.file_name().to_string_lossy().into_owned();
                on_disk.push((
                    svc.file_name().to_string_lossy().into_owned(),
                    name.trim_end_matches(".json").to_owned(),
                ));
            }
        }
        on_disk.sort();
        let mut table: Vec<_> = files::FILES
            .iter()
            .map(|(s, f, _)| ((*s).to_owned(), (*f).to_owned()))
            .collect();
        table.sort();
        assert_eq!(table, on_disk);
    }

    #[test]
    fn every_event_generates_with_defaults() {
        let mut n = 0;
        for s in services() {
            for e in events(s).unwrap() {
                generate_event(s, e, &HashMap::new())
                    .unwrap_or_else(|err| panic!("{s} {e}: {err}"));
                n += 1;
            }
        }
        assert_eq!(n, 68);
    }

    #[test]
    fn templates_use_only_variable_tags() {
        for (s, f, t) in files::FILES {
            assert!(mustache::only_variables(t), "{s}/{f}");
        }
    }

    #[test]
    fn encodings_match_python() {
        assert_eq!(encode("url", "a b/c+d~é"), "a%20b/c%2Bd~%C3%A9");
        assert_eq!(encode("base64", "Hello"), "SGVsbG8=");
        assert_eq!(encode("other", "x y"), "x y");
        assert_eq!(md5_hex(""), "d41d8cd98f00b204e9800998ecf8427e");
    }

    #[test]
    fn camel_case_and_hyphenated_tags_keep_upstream_quirks() {
        // `--restApiId` arrives as `restapiid`; the template reads `restApiId`, which
        // `transform` fills with the default.
        let given = HashMap::from([("restapiid".to_owned(), "zzz".to_owned())]);
        let out = generate_event("apigateway", "authorizer", &given).unwrap();
        assert!(!out.contains("zzz"));
        let given = HashMap::from([("account_id".to_owned(), "999".to_owned())]);
        let out = generate_event("apigateway", "authorizer", &given).unwrap();
        assert!(out.contains(":999:"));
    }
}
