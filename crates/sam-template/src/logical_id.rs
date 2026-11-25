//! Stable, hash-suffixed logical IDs.
//!
//! Upstream: `samtranslator/translator/logical_id_generator.py`. The hash is the first
//! 10 hex digits of SHA-1 over `json.dumps(data, separators=(",", ":"), sort_keys=True)`
//! (a string is hashed as is). Changing any byte here changes CloudFormation logical IDs
//! of user resources, which replaces them on deploy.

use serde_json::Value;
use sha1::{Digest, Sha1};

use crate::pyjson;

/// Hex SHA-1 of `data` (`hashlib.sha1(data).hexdigest()`).
pub fn sha1_hex(data: &[u8]) -> String {
    hex::encode(Sha1::digest(data))
}

/// Python truthiness of a JSON-shaped value (`if data_obj:`).
pub fn is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

/// Port of `LogicalIdGenerator`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogicalIdGenerator {
    prefix: String,
    data_str: String,
    data_hash: Option<String>,
}

impl LogicalIdGenerator {
    /// Upstream `HASH_LENGTH`; part of the stability contract.
    pub const HASH_LENGTH: usize = 10;

    /// `LogicalIdGenerator(prefix, data_obj=None, data_hash=None)`.
    pub fn new(
        prefix: impl Into<String>,
        data_obj: Option<&Value>,
        data_hash: Option<&str>,
    ) -> Self {
        let data_str = match data_obj {
            Some(d) if is_truthy(d) => Self::stringify(d),
            _ => String::new(),
        };
        LogicalIdGenerator {
            prefix: prefix.into(),
            data_str,
            data_hash: data_hash.map(str::to_owned),
        }
    }

    /// The string that is hashed (`_stringify`).
    pub fn data_str(&self) -> &str {
        &self.data_str
    }

    /// `gen()`: prefix followed by the 10-digit hash (or just the prefix without data).
    pub fn gen(&self) -> String {
        format!("{}{}", self.prefix, self.get_hash(Self::HASH_LENGTH))
    }

    /// `get_hash(length)`: a supplied non-empty `data_hash` wins, else SHA-1 of the data.
    pub fn get_hash(&self, length: usize) -> String {
        if let Some(h) = self.data_hash.as_deref().filter(|h| !h.is_empty()) {
            return h.chars().take(length).collect();
        }
        if self.data_str.is_empty() {
            return String::new();
        }
        sha1_hex(self.data_str.as_bytes())
            .chars()
            .take(length)
            .collect()
    }

    /// `_stringify(data)`: strings unchanged, everything else compact sorted JSON.
    pub fn stringify(data: &Value) -> String {
        match data {
            Value::String(s) => s.clone(),
            other => pyjson::dumps_compact_sorted(other),
        }
    }
}

#[cfg(test)]
mod tests {
    //! Ported from upstream `tests/translator/test_logical_id_generator.py` (the cases
    //! that do not mock `_stringify`/`get_hash`; the mocked ones test Python call
    //! plumbing and are covered by the direct assertions below).
    use super::*;
    use serde_json::json;

    const PREFIX: &str = "prefix";

    #[test]
    fn gen_no_data() {
        let g = LogicalIdGenerator::new(PREFIX, None, None);
        assert_eq!(g.gen(), PREFIX);
        assert_eq!(g.gen(), g.gen());
    }

    #[test]
    fn gen_dict_data() {
        let data = json!({"foo": "bar"});
        let g = LogicalIdGenerator::new(PREFIX, Some(&data), None);
        let want = &sha1_hex(br#"{"foo":"bar"}"#)[..10];
        assert_eq!(g.gen(), format!("{PREFIX}{want}"));
        assert_eq!(g.gen(), g.gen());
    }

    #[test]
    fn gen_hash_data_override() {
        let data = json!({"foo": "bar"});
        let g = LogicalIdGenerator::new(PREFIX, Some(&data), Some("6b86b273ff"));
        assert_eq!(g.gen(), "prefix6b86b273ff");
    }

    #[test]
    fn gen_hash_data_empty() {
        let data = json!({"foo": "bar"});
        let g = LogicalIdGenerator::new(PREFIX, Some(&data), Some(""));
        let plain = LogicalIdGenerator::new(PREFIX, Some(&data), None);
        assert_eq!(g.gen(), plain.gen());
    }

    #[test]
    fn gen_stability_with_copy() {
        let data = json!({"foo": "bar", "a": "b"});
        let old = LogicalIdGenerator::new(PREFIX, Some(&data), None).gen();
        let new = LogicalIdGenerator::new(PREFIX, Some(&data.clone()), None).gen();
        assert_eq!(old, new);
    }

    #[test]
    fn gen_stability_with_different_dict_ordering() {
        let data = json!({"foo": "bar", "nested": {"a": "b", "c": "d"}});
        let other: Value =
            serde_json::from_str(r#"{"nested": {"c": "d", "a": "b"}, "foo": "bar"}"#).unwrap();
        assert_eq!(
            LogicalIdGenerator::new(PREFIX, Some(&data), None).gen(),
            LogicalIdGenerator::new(PREFIX, Some(&other), None).gen()
        );
    }

    #[test]
    fn gen_changes_on_different_dict_data() {
        let data = json!({"foo": "bar", "nested": {"a": "b", "c": "d"}});
        let other = json!({"foo2": "bar", "nested": {"a": "b", "c": "d"}});
        assert_ne!(
            LogicalIdGenerator::new(PREFIX, Some(&data), None).gen(),
            LogicalIdGenerator::new(PREFIX, Some(&other), None).gen()
        );
    }

    #[test]
    fn gen_changes_on_different_string_data() {
        assert_ne!(
            LogicalIdGenerator::new(PREFIX, Some(&json!("some data")), None).gen(),
            LogicalIdGenerator::new(PREFIX, Some(&json!("some other data")), None).gen()
        );
    }

    #[test]
    fn get_hash_is_sha1_prefix() {
        let g = LogicalIdGenerator::new(PREFIX, Some(&json!("some data")), None);
        assert_eq!(g.get_hash(10), &sha1_hex(b"some data")[..10]);
        // Known value, computed with Python hashlib.
        assert_eq!(
            sha1_hex(b"some data"),
            "baf34551fecb48acc3da868eb85e1b6dac9de356"
        );
    }

    #[test]
    fn get_hash_no_data() {
        for empty in [
            json!(""),
            json!({}),
            json!([]),
            json!(null),
            json!(0),
            json!(false),
        ] {
            assert_eq!(
                LogicalIdGenerator::new(PREFIX, Some(&empty), None).get_hash(10),
                ""
            );
        }
    }

    #[test]
    fn stringify_basic_objects() {
        assert_eq!(
            LogicalIdGenerator::stringify(&json!({"a": "b", "c": [4, 3, 1]})),
            r#"{"a":"b","c":[4,3,1]}"#
        );
    }

    #[test]
    fn stringify_basic_objects_sorting() {
        let data: Value = serde_json::from_str(r#"{"c": [4, 3, 1], "a": "b"}"#).unwrap();
        assert_eq!(
            LogicalIdGenerator::stringify(&data),
            r#"{"a":"b","c":[4,3,1]}"#
        );
    }

    #[test]
    fn stringify_array_sorting() {
        let data: Value = serde_json::from_str(r#"["a", 1, {"z": "x", "b": "d"}]"#).unwrap();
        assert_eq!(
            LogicalIdGenerator::stringify(&data),
            r#"["a",1,{"b":"d","z":"x"}]"#
        );
    }

    #[test]
    fn stringify_strings() {
        assert_eq!(
            LogicalIdGenerator::stringify(&json!("some data")),
            "some data"
        );
    }
}
