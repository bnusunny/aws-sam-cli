//! AWS managed policy lookup (upstream `ManagedPolicyLoader`, IAM `ListPolicies` with
//! `Scope=AWS`).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::partition::aws_managed_policy_arn;
use super::AwsError;

/// Name -> ARN of AWS managed policies. Upstream caches the first successful load per
/// loader; implementations should do the same.
pub trait ManagedPolicyLoader: Send + Sync {
    fn load(&self) -> Result<BTreeMap<String, String>, AwsError>;
}

/// A fixed map, counting calls. [`FixtureManagedPolicies::for_partition`] is the exact
/// map `test_translator.py::_compare_transform` gives its mocked loader.
#[derive(Debug, Default)]
pub struct FixtureManagedPolicies {
    policies: BTreeMap<String, String>,
    loads: AtomicUsize,
}

impl FixtureManagedPolicies {
    pub fn new(policies: BTreeMap<String, String>) -> Self {
        FixtureManagedPolicies {
            policies,
            loads: AtomicUsize::new(0),
        }
    }

    /// Upstream's translator-test map for `partition` (`aws`, `aws-cn`, `aws-us-gov`).
    pub fn for_partition(partition: &str) -> Self {
        let mut m = BTreeMap::new();
        for name in [
            "service-role/AWSLambdaBasicExecutionRole",
            "AmazonDynamoDBFullAccess",
            "AmazonDynamoDBReadOnlyAccess",
            "service-role/AWSLambdaRole",
        ] {
            let short = name.rsplit('/').next().unwrap_or(name);
            m.insert(short.to_owned(), aws_managed_policy_arn(partition, name));
        }
        if partition == "aws" {
            m.insert(
                "AWSXrayWriteOnlyAccess".into(),
                "arn:aws:iam::aws:policy/AWSXrayWriteOnlyAccess".into(),
            );
        } else {
            m.insert(
                "AWSXRayDaemonWriteAccess".into(),
                aws_managed_policy_arn(partition, "AWSXRayDaemonWriteAccess"),
            );
        }
        Self::new(m)
    }

    /// How many times [`ManagedPolicyLoader::load`] was called.
    pub fn load_count(&self) -> usize {
        self.loads.load(Ordering::SeqCst)
    }
}

impl ManagedPolicyLoader for FixtureManagedPolicies {
    fn load(&self) -> Result<BTreeMap<String, String>, AwsError> {
        self.loads.fetch_add(1, Ordering::SeqCst);
        Ok(self.policies.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_map_matches_upstream_mock() {
        let aws = FixtureManagedPolicies::for_partition("aws").load().unwrap();
        assert_eq!(
            aws["AWSLambdaBasicExecutionRole"],
            "arn:aws:iam::aws:policy/service-role/AWSLambdaBasicExecutionRole"
        );
        assert_eq!(
            aws["AWSXrayWriteOnlyAccess"],
            "arn:aws:iam::aws:policy/AWSXrayWriteOnlyAccess"
        );
        assert_eq!(aws.len(), 5);
        let cn = FixtureManagedPolicies::for_partition("aws-cn");
        let m = cn.load().unwrap();
        assert_eq!(
            m["AWSXRayDaemonWriteAccess"],
            "arn:aws-cn:iam::aws:policy/AWSXRayDaemonWriteAccess"
        );
        assert!(!m.contains_key("AWSXrayWriteOnlyAccess"));
        assert_eq!(cn.load_count(), 1);
    }
}
