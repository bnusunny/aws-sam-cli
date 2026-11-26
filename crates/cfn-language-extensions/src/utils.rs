//! `samcli/lib/cfn_language_extensions/utils.py`.

use serde_json::{Map, Value};

use crate::models::{TemplateProcessingContext, PACKAGEABLE_RESOURCE_ARTIFACT_PROPERTIES};

pub const FOREACH_PREFIX: &str = "Fn::ForEach::";
pub const FOREACH_REQUIRED_ELEMENTS: usize = 3;

pub const PSEUDO_PARAMETERS: [&str; 8] = [
    "AWS::AccountId",
    "AWS::NotificationARNs",
    "AWS::NoValue",
    "AWS::Partition",
    "AWS::Region",
    "AWS::StackId",
    "AWS::StackName",
    "AWS::URLSuffix",
];

pub fn is_pseudo_parameter(name: &str) -> bool {
    PSEUDO_PARAMETERS.contains(&name)
}

pub fn derive_partition(region: &str) -> &'static str {
    if region.starts_with("cn-") {
        "aws-cn"
    } else if region.starts_with("us-gov-") {
        "aws-us-gov"
    } else if region.starts_with("eusc-") {
        "aws-eusc"
    } else {
        "aws"
    }
}

pub fn derive_url_suffix(region: &str) -> &'static str {
    if region.starts_with("cn-") {
        "amazonaws.com.cn"
    } else if region.starts_with("eusc-") {
        "amazonaws.eu"
    } else {
        "amazonaws.com"
    }
}

pub fn is_foreach_key(key: &str) -> bool {
    key.starts_with(FOREACH_PREFIX)
}

/// `Fn::*`, `Ref` or `Condition`.
pub fn is_intrinsic_key(key: &str) -> bool {
    key.starts_with("Fn::") || key == "Ref" || key == "Condition"
}

/// A `{"Ref": X}` the resolver kept because X is a pseudo parameter or a template
/// parameter it had no value for.
pub fn is_unresolved_param_or_pseudo_ref(value: &Value, ctx: &TemplateProcessingContext) -> bool {
    let Some(("Ref", Value::String(target))) = crate::pyval::single_key(value) else {
        return false;
    };
    is_pseudo_parameter(target) || ctx.has_template_parameter(target)
}

/// `_SAM_GENERATED_MAPPING_PREFIXES`: `SAM<leaf>` for every artifact property, plus
/// `SAMLayers`, first-seen order.
pub fn sam_generated_mapping_prefixes() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (_, props) in PACKAGEABLE_RESOURCE_ARTIFACT_PROPERTIES {
        for p in *props {
            let leaf = p.rsplit('.').next().unwrap_or(p);
            let prefix = format!("SAM{leaf}");
            if !out.contains(&prefix) {
                out.push(prefix);
            }
        }
    }
    if !out.iter().any(|p| p == "SAMLayers") {
        out.push("SAMLayers".into());
    }
    out
}

/// `is_sam_generated_mapping`: `SAM<Leaf>` followed by an alphanumeric character.
pub fn is_sam_generated_mapping(mapping_name: &str) -> bool {
    if mapping_name.is_empty() {
        return false;
    }
    for prefix in sam_generated_mapping_prefixes() {
        if mapping_name == prefix {
            return false;
        }
        if let Some(rest) = mapping_name.strip_prefix(prefix.as_str()) {
            if rest.chars().next().is_some_and(char::is_alphanumeric) {
                return true;
            }
        }
    }
    false
}

/// `iter_regular_resources`: non-`Fn::ForEach` resources whose value is a mapping.
pub fn iter_regular_resources(
    template: &Map<String, Value>,
) -> Vec<(&String, &Map<String, Value>)> {
    match template.get("Resources") {
        Some(Value::Object(r)) => r
            .iter()
            .filter(|(k, _)| !is_foreach_key(k))
            .filter_map(|(k, v)| v.as_object().map(|o| (k, o)))
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partitions() {
        assert_eq!(derive_partition("cn-north-1"), "aws-cn");
        assert_eq!(derive_partition("us-gov-west-1"), "aws-us-gov");
        assert_eq!(derive_partition("eusc-de-east-1"), "aws-eusc");
        assert_eq!(derive_partition("us-east-1"), "aws");
        assert_eq!(derive_url_suffix("cn-north-1"), "amazonaws.com.cn");
        assert_eq!(derive_url_suffix("eusc-de-east-1"), "amazonaws.eu");
        assert_eq!(derive_url_suffix("eu-west-1"), "amazonaws.com");
    }

    #[test]
    fn generated_mapping_names() {
        assert!(is_sam_generated_mapping("SAMCodeUriServices"));
        assert!(!is_sam_generated_mapping("SAMCodeUri"));
        // `SAMCode` is also a prefix, so `SAMCodeUri-x` counts, as upstream.
        assert!(is_sam_generated_mapping("SAMCodeUri-x"));
        assert!(!is_sam_generated_mapping("MyMap"));
        assert!(!is_sam_generated_mapping(""));
        assert_eq!(sam_generated_mapping_prefixes().len(), 21);
    }
}
