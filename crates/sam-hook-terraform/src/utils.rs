//! `hook_packages/terraform/lib/utils.py`, `hooks/prepare/utilities.py` and
//! `samcli/lib/utils/hash.py::str_checksum`.

use std::sync::OnceLock;

use md5::{Digest, Md5};
use regex::Regex;
use serde_json::Value;

use crate::pyfmt::str_value;
use crate::types::Resolved;

/// Max logical id length is 255: 247 human-readable characters plus an 8-character hash.
const LOGICAL_ID_HASH_LEN: usize = 8;
const LOGICAL_ID_MAX_HUMAN_LEN: usize = 247;

/// `str_checksum(content)`: the md5 hex digest of the UTF-8 bytes.
pub fn str_checksum(content: &str) -> String {
    hex::encode(Md5::digest(content.as_bytes()))
}

/// `build_cfn_logical_id`: drops non-alphanumerics, upper-cases the first alphanumeric and
/// the one after each dropped character, then appends the upper-cased first 8 characters
/// of the address md5.
///
/// shortcut: Rust's `char::is_alphanumeric` stands in for Python's `str.isalnum`; they
/// differ for a few combining marks, which never appear in Terraform addresses in practice.
pub fn build_cfn_logical_id(tf_address: &str) -> String {
    // Each entry is one input character's contribution (`str.upper()` can yield several).
    let mut chars: Vec<String> = Vec::new();
    let mut next_upper = true;
    for c in tf_address.chars() {
        if chars.len() == LOGICAL_ID_MAX_HUMAN_LEN {
            break;
        }
        if !c.is_alphanumeric() {
            next_upper = true;
            continue;
        }
        if next_upper {
            chars.push(c.to_uppercase().collect());
            next_upper = false;
        } else {
            chars.push(c.to_string());
        }
    }
    let human: String = chars.concat();
    let hash: String = str_checksum(tf_address)[..LOGICAL_ID_HASH_LEN].to_uppercase();
    human + &hash
}

/// The argument of `_calculate_configuration_attribute_value_hash`: a planned-value string
/// or a list of resolved configuration references.
#[derive(Debug, Clone, Copy)]
pub enum HashInput<'a> {
    Str(&'a str),
    Resolved(&'a [Resolved]),
}

/// `_calculate_configuration_attribute_value_hash`.
///
/// shortcut: upstream crashes (`AttributeError`) on a non-string constant; this hashes its
/// Python `str()` instead.
pub fn calculate_configuration_attribute_value_hash(input: HashInput<'_>) -> String {
    let mut md5 = Md5::new();
    match input {
        HashInput::Str(s) => md5.update(s.as_bytes()),
        HashInput::Resolved(refs) => {
            let mut keys: Vec<String> = refs.iter().map(resolved_hash_key).collect();
            keys.sort();
            for k in keys {
                md5.update(k.as_bytes());
            }
        }
    }
    hex::encode(md5.finalize())
}

/// The per-reference sort key / hash input: the constant, or `f"{module_address}.{value}"`
/// (`None.` for the root module, as upstream formats it).
fn resolved_hash_key(r: &Resolved) -> String {
    match r {
        Resolved::Constant(v) => str_value(v),
        Resolved::Reference {
            value,
            module_address,
        } => format!("{}.{value}", module_address.as_deref().unwrap_or("None")),
    }
}

/// `get_sam_metadata_planned_resource_value_attribute`: `values.triggers.<attr>`.
pub fn get_sam_metadata_planned_resource_value_attribute<'a>(
    sam_metadata_resource_planned_values: &'a Value,
    attr_name: &str,
) -> Option<&'a Value> {
    sam_metadata_resource_planned_values
        .get("values")?
        .get("triggers")?
        .get(attr_name)
        .filter(|v| !v.is_null())
}

/// `get_configuration_address`: strips every `[...]` index from an address.
pub fn get_configuration_address(address: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[[^\[\]]*\]").expect("static regex"))
        .replace_all(address, "")
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    // tests/unit/hook_packages/terraform/lib/test_utils.py
    #[test]
    fn build_cfn_logical_id_cases() {
        for (address, human) in [
            ("aws_lambda_function.func1", "AwsLambdaFunctionFunc1"),
            (
                "module.m1.aws_lambda_function.func1",
                "ModuleM1AwsLambdaFunctionFunc1",
            ),
            ("aws_lambda_function.func1[0]", "AwsLambdaFunctionFunc10"),
            (
                "module.m1[\"key\"].aws_lambda_function.func1",
                "ModuleM1KeyAwsLambdaFunctionFunc1",
            ),
        ] {
            let id = build_cfn_logical_id(address);
            let hash = str_checksum(address)[..8].to_uppercase();
            assert_eq!(id, format!("{human}{hash}"));
        }
    }

    #[test]
    fn build_cfn_logical_id_truncates_long_addresses() {
        let address = format!("aws_lambda_function.{}", "a".repeat(300));
        let id = build_cfn_logical_id(&address);
        assert_eq!(id.len(), 255);
        assert!(id.starts_with("AwsLambdaFunctionA"));
    }

    #[test]
    fn configuration_address() {
        assert_eq!(
            get_configuration_address("module.m1[0].aws_lambda_function.f[\"a\"]"),
            "module.m1.aws_lambda_function.f"
        );
    }

    #[test]
    fn hash_of_references_is_order_independent() {
        let a = Resolved::Constant(Value::String("a".into()));
        let b = Resolved::Reference {
            value: "aws_s3_bucket.b.id".into(),
            module_address: None,
        };
        let h1 = calculate_configuration_attribute_value_hash(HashInput::Resolved(&[
            a.clone(),
            b.clone(),
        ]));
        let h2 = calculate_configuration_attribute_value_hash(HashInput::Resolved(&[b, a]));
        assert_eq!(h1, h2);
        let mut md5 = Md5::new();
        md5.update(b"None.aws_s3_bucket.b.id");
        md5.update(b"a");
        assert_eq!(h1, hex::encode(md5.finalize()));
        assert_eq!(
            calculate_configuration_attribute_value_hash(HashInput::Str("x")),
            str_checksum("x")
        );
    }
}
