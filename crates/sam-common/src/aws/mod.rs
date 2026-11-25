//! AWS context and the AWS lookups the translator needs, as traits with in-memory fakes.
//!
//! The translator and template code never talk to AWS directly (ARCHITECTURE.md §4):
//! they take these traits, the CLI wires SDK-backed implementations (added with the
//! commands that need them), and tests use the fakes here, which mirror upstream's test
//! mocks (`tests/translator/test_translator.py`). Nothing in this module reads
//! credentials or opens a connection.
//!
//! * [`AwsContext`]: region, partition, account (upstream: boto session region,
//!   `ArnGenerator.get_partition_name`, `SamParameterValues.add_pseudo_parameter_values`).
//! * [`iam::ManagedPolicyLoader`]: AWS managed policy name -> ARN (IAM `ListPolicies`).
//! * [`sar::ServerlessRepo`]: Serverless Application Repository calls used by
//!   `ServerlessAppPlugin`.
//!
//! S3 and CloudFormation traits are not here yet: the translator does not call them;
//! they arrive with `package`/`deploy`.

pub mod cloudformation;
pub mod ecr;
pub mod iam;
pub mod partition;
pub mod s3;
pub mod sar;

pub use iam::{FixtureManagedPolicies, ManagedPolicyLoader};
pub use partition::{generate_arn, region_to_partition};
pub use sar::{FixtureServerlessRepo, SarError, ServerlessRepo};

/// Errors from an AWS lookup.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AwsError {
    /// Upstream `NoRegionFound`.
    #[error("AWS Region cannot be found")]
    NoRegionFound,
    /// A service returned an error (botocore `ClientError`).
    #[error("{code}: {message}")]
    Service { code: String, message: String },
    /// The call failed without a service response (botocore's non-`ClientError`
    /// exceptions: no credentials, connection, timeout), with botocore's message.
    #[error("{0}")]
    Client(String),
}

/// Where the code "runs": the region (and so partition) and the account.
pub trait AwsContext: Send + Sync {
    /// The session region (`boto3.session.Session().region_name`), if any.
    fn region(&self) -> Option<&str>;

    /// The account ID, if known. The translator leaves `${AWS::AccountId}` unresolved.
    fn account_id(&self) -> Option<&str> {
        None
    }

    /// `ArnGenerator.get_partition_name()`: the partition of [`Self::region`].
    fn partition(&self) -> Result<&'static str, AwsError> {
        self.region()
            .map(region_to_partition)
            .ok_or(AwsError::NoRegionFound)
    }
}

/// An explicit region/account, for tests and for `--region`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StaticAwsContext {
    pub region: Option<String>,
    pub account_id: Option<String>,
}

impl StaticAwsContext {
    pub fn new(region: impl Into<String>) -> Self {
        StaticAwsContext {
            region: Some(region.into()),
            account_id: None,
        }
    }
}

impl AwsContext for StaticAwsContext {
    fn region(&self) -> Option<&str> {
        self.region.as_deref()
    }
    fn account_id(&self) -> Option<&str> {
        self.account_id.as_deref()
    }
}

/// The three (partition, region) pairs upstream's translator tests run every success
/// fixture in.
pub const TEST_PARTITIONS: [(&str, &str); 3] = [
    ("aws", "ap-southeast-1"),
    ("aws-cn", "cn-north-1"),
    ("aws-us-gov", "us-gov-west-1"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partition_follows_region() {
        assert_eq!(
            StaticAwsContext::new("cn-north-1").partition(),
            Ok("aws-cn")
        );
        assert_eq!(
            StaticAwsContext::default().partition(),
            Err(AwsError::NoRegionFound)
        );
    }
}
