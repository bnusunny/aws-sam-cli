//! Region -> partition and ARN construction.
//!
//! Upstream: `samtranslator/translator/arn_generator.py` (`_region_to_partition`,
//! `ArnGenerator.generate_arn`). Ported tests: `tests/translator/test_arn_generator.py`.

/// `_region_to_partition`: prefix match on the lower-cased region, default `aws`.
pub fn region_to_partition(region: &str) -> &'static str {
    const MAP: [(&str, &str); 7] = [
        ("cn-", "aws-cn"),
        ("us-iso-", "aws-iso"),
        ("us-isob", "aws-iso-b"),
        ("us-gov", "aws-us-gov"),
        ("eu-isoe", "aws-iso-e"),
        ("us-isof", "aws-iso-f"),
        ("eusc-", "aws-eusc"),
    ];
    let r = region.to_lowercase();
    MAP.iter()
        .find(|(prefix, _)| r.starts_with(prefix))
        .map_or("aws", |(_, p)| p)
}

/// `ArnGenerator.generate_arn`. `region: None` writes `${AWS::Region}`; `Some("")` omits
/// it (S3-style ARNs). Returns `None` when `service` or `resource` is empty (upstream
/// raises `RuntimeError`).
pub fn generate_arn(
    partition: &str,
    service: &str,
    resource: &str,
    include_account_id: bool,
    region: Option<&str>,
) -> Option<String> {
    if service.is_empty() || resource.is_empty() {
        return None;
    }
    let region = region.unwrap_or("${AWS::Region}");
    let account = if include_account_id {
        "${AWS::AccountId}:"
    } else {
        ""
    };
    Some(format!(
        "arn:{partition}:{service}:{region}:{account}{resource}"
    ))
}

/// `ArnGenerator.generate_aws_managed_policy_arn`.
pub fn aws_managed_policy_arn(partition: &str, policy_name: &str) -> String {
    format!("arn:{partition}:iam::aws:policy/{policy_name}")
}

/// `ArnGenerator.generate_dynamodb_table_arn`.
pub fn dynamodb_table_arn(partition: &str, region: &str, table_name: &str) -> String {
    format!("arn:{partition}:dynamodb:{region}:${{AWS::AccountId}}:table/{table_name}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_partition_name() {
        for (region, want) in [
            ("us-east-1", "aws"),
            ("cn-east-1", "aws-cn"),
            ("us-gov-west-1", "aws-us-gov"),
            ("us-isob-east-1", "aws-iso-b"),
            ("eu-isoe-west-1", "aws-iso-e"),
            ("US-EAST-1", "aws"),
            ("us-isof-east-1", "aws-iso-f"),
            ("eusc-de-east-1", "aws-eusc"),
            ("us-iso-east-1", "aws-iso"),
        ] {
            assert_eq!(region_to_partition(region), want, "{region}");
        }
    }

    #[test]
    fn generate_dynamodb_table_arn() {
        assert_eq!(
            dynamodb_table_arn("${AWS::Partition}", "us-west-1", "DdbTable"),
            "arn:${AWS::Partition}:dynamodb:us-west-1:${AWS::AccountId}:table/DdbTable"
        );
    }

    #[test]
    fn generate_arn_with_empty_region() {
        assert_eq!(
            generate_arn("aws", "weirdo", "my_resource", true, Some("")).unwrap(),
            "arn:aws:weirdo::${AWS::AccountId}:my_resource"
        );
    }

    #[test]
    fn generate_arn_without_region_provided() {
        assert_eq!(
            generate_arn("aws", "weirdo", "my_resource", true, None).unwrap(),
            "arn:aws:weirdo:${AWS::Region}:${AWS::AccountId}:my_resource"
        );
        assert_eq!(generate_arn("aws", "", "r", true, None), None);
        assert_eq!(
            generate_arn("aws", "s3", "b", false, Some("")).unwrap(),
            "arn:aws:s3::b"
        );
    }
}
