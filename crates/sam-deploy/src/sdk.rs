//! aws-sdk-rust implementations of the `sam_common::aws::{s3, cloudformation, ecr}` traits:
//! what the CLI wires in for real use. Each method maps the trait's request to one SDK
//! call and the response (or service error code/message) back. Nothing in sam-rs's tests
//! builds these against a real endpoint: the unit tests below use `aws-smithy-mocks`
//! clients, which answer in-process.

use std::collections::HashMap;

use aws_sdk_cloudformation as cfn;
use aws_sdk_ecr as ecr;
use aws_sdk_s3 as s3;
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};

use sam_common::aws::cloudformation::{
    ChangeSetDescription, ChangeSetSummary, CloudFormationApi, CreateChangeSetInput,
    CreateChangeSetOutput, DeleteStackInput, DeploymentConfig, ExecuteChangeSetInput,
    ResourceChange, Stack, StackEvent, StackEventsPage, StackOutput, Tag,
};
use sam_common::aws::ecr::{AuthorizationData, EcrApi, ImageFailure};
use sam_common::aws::s3::{s3_endpoint_url, BoxFuture, PutObjectOutput, PutObjectRequest, S3Api};
use sam_common::aws::AwsError;

/// SDK error -> `AwsError::Service { code, message }` (code `Unknown` when the service
/// sent none). Every SDK crate re-exports the same `SdkError`.
fn service_error<E, R>(e: SdkError<E, R>) -> AwsError
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
    R: std::fmt::Debug + Send + Sync + 'static,
{
    let code = e
        .code()
        .map(str::to_string)
        .unwrap_or_else(|| "Unknown".into());
    let message = e
        .message()
        .map(str::to_string)
        .unwrap_or_else(|| aws_sdk_s3::error::DisplayErrorContext(&e).to_string());
    AwsError::Service { code, message }
}

/// Load the shared SDK config the way the CLI resolves `--region` / `--profile`
/// (environment, profile files, SSO, IMDS). Only the CLI calls this.
pub async fn load_config(region: Option<String>, profile: Option<String>) -> aws_config::SdkConfig {
    let mut loader = aws_config::defaults(aws_config::BehaviorVersion::latest());
    if let Some(r) = region {
        loader = loader.region(aws_config::Region::new(r));
    }
    if let Some(p) = profile {
        loader = loader.profile_name(p);
    }
    loader.load().await
}

// ---------------------------------------------------------------------------------------
// S3

pub struct SdkS3 {
    client: s3::Client,
    endpoint: String,
}

impl SdkS3 {
    pub fn new(client: s3::Client, region: &str) -> Self {
        SdkS3 {
            client,
            endpoint: s3_endpoint_url(region),
        }
    }

    pub fn from_config(config: &aws_config::SdkConfig) -> Self {
        let region = config
            .region()
            .map(|r| r.to_string())
            .unwrap_or_else(|| "us-east-1".into());
        Self::new(s3::Client::new(config), &region)
    }
}

impl S3Api for SdkS3 {
    fn head_object<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, Result<(), AwsError>> {
        Box::pin(async move {
            self.client
                .head_object()
                .bucket(bucket)
                .key(key)
                .send()
                .await
                .map(|_| ())
                .map_err(service_error)
        })
    }

    fn put_object(
        &self,
        request: PutObjectRequest,
    ) -> BoxFuture<'_, Result<PutObjectOutput, AwsError>> {
        Box::pin(async move {
            let metadata = request
                .metadata
                .map(|m| m.into_iter().collect::<HashMap<String, String>>());
            let out = self
                .client
                .put_object()
                .bucket(request.bucket)
                .key(request.key)
                .body(s3::primitives::ByteStream::from(request.body))
                .server_side_encryption(s3::types::ServerSideEncryption::from(
                    request.server_side_encryption.as_str(),
                ))
                .set_ssekms_key_id(request.sse_kms_key_id)
                .set_metadata(metadata)
                .send()
                .await
                .map_err(service_error)?;
            Ok(PutObjectOutput {
                version_id: out.version_id,
            })
        })
    }

    fn delete_object<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, Result<(), AwsError>> {
        Box::pin(async move {
            self.client
                .delete_object()
                .bucket(bucket)
                .key(key)
                .send()
                .await
                .map(|_| ())
                .map_err(service_error)
        })
    }

    fn list_objects_v2<'a>(
        &'a self,
        bucket: &'a str,
        prefix: &'a str,
    ) -> BoxFuture<'a, Result<Vec<String>, AwsError>> {
        Box::pin(async move {
            let out = self
                .client
                .list_objects_v2()
                .bucket(bucket)
                .prefix(prefix)
                .send()
                .await
                .map_err(service_error)?;
            Ok(out
                .contents
                .unwrap_or_default()
                .into_iter()
                .filter_map(|o| o.key)
                .collect())
        })
    }

    fn get_object_tagging<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, AwsError>> {
        Box::pin(async move {
            let out = self
                .client
                .get_object_tagging()
                .bucket(bucket)
                .key(key)
                .send()
                .await
                .map_err(service_error)?;
            Ok(out.version_id)
        })
    }

    fn endpoint_url(&self) -> String {
        self.endpoint.clone()
    }
}

// ---------------------------------------------------------------------------------------
// CloudFormation

pub struct SdkCloudFormation {
    client: cfn::Client,
}

impl SdkCloudFormation {
    pub fn new(client: cfn::Client) -> Self {
        SdkCloudFormation { client }
    }

    pub fn from_config(config: &aws_config::SdkConfig) -> Self {
        Self::new(cfn::Client::new(config))
    }
}

fn micros(t: &cfn::primitives::DateTime) -> i64 {
    t.secs() * 1_000_000 + i64::from(t.subsec_nanos() / 1000)
}

fn deployment_config(d: Option<DeploymentConfig>) -> Option<cfn::types::DeploymentConfig> {
    d.map(|d| {
        cfn::types::DeploymentConfig::builder()
            .mode(cfn::types::DeploymentConfigMode::from(d.mode.as_str()))
            .set_disable_rollback(d.disable_rollback)
            .build()
    })
}

fn to_stack(s: cfn::types::Stack) -> Stack {
    Stack {
        stack_name: s.stack_name.unwrap_or_default(),
        stack_id: s.stack_id.unwrap_or_default(),
        stack_status: s
            .stack_status
            .map(|x| x.as_str().to_string())
            .unwrap_or_default(),
        stack_status_reason: s.stack_status_reason,
        outputs: s.outputs.map(|o| {
            o.into_iter()
                .map(|o| StackOutput {
                    output_key: o.output_key.unwrap_or_default(),
                    output_value: o.output_value,
                    description: o.description,
                })
                .collect()
        }),
        tags: s.tags.map(|t| {
            t.into_iter()
                .map(|t| Tag {
                    key: t.key.unwrap_or_default(),
                    value: t.value.unwrap_or_default(),
                })
                .collect()
        }),
        enable_termination_protection: s.enable_termination_protection.unwrap_or(false),
    }
}

impl CloudFormationApi for SdkCloudFormation {
    fn describe_stacks<'a>(
        &'a self,
        stack_name: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Stack>, AwsError>> {
        Box::pin(async move {
            let out = self
                .client
                .describe_stacks()
                .stack_name(stack_name)
                .send()
                .await
                .map_err(service_error)?;
            Ok(out
                .stacks
                .unwrap_or_default()
                .into_iter()
                .map(to_stack)
                .collect())
        })
    }

    fn get_template_summary<'a>(
        &'a self,
        stack_name: &'a str,
    ) -> BoxFuture<'a, Result<Vec<String>, AwsError>> {
        Box::pin(async move {
            let out = self
                .client
                .get_template_summary()
                .stack_name(stack_name)
                .send()
                .await
                .map_err(service_error)?;
            Ok(out
                .parameters
                .unwrap_or_default()
                .into_iter()
                .filter_map(|p| p.parameter_key)
                .collect())
        })
    }

    fn create_change_set(
        &self,
        input: CreateChangeSetInput,
    ) -> BoxFuture<'_, Result<CreateChangeSetOutput, AwsError>> {
        Box::pin(async move {
            let parameters: Vec<cfn::types::Parameter> = input
                .parameters
                .into_iter()
                .map(|p| {
                    cfn::types::Parameter::builder()
                        .parameter_key(p.parameter_key)
                        .set_parameter_value(p.parameter_value)
                        .set_use_previous_value(p.use_previous_value)
                        .build()
                })
                .collect();
            let tags: Vec<cfn::types::Tag> = input
                .tags
                .into_iter()
                .map(|t| cfn::types::Tag::builder().key(t.key).value(t.value).build())
                .collect();
            let out = self
                .client
                .create_change_set()
                .change_set_name(input.change_set_name)
                .stack_name(input.stack_name)
                .set_template_body(input.template_body)
                .set_template_url(input.template_url)
                .change_set_type(cfn::types::ChangeSetType::from(
                    input.change_set_type.as_str(),
                ))
                .set_parameters(Some(parameters))
                .set_description(input.description)
                .set_tags(Some(tags))
                .set_capabilities(input.capabilities.map(|c| {
                    c.iter()
                        .map(|c| cfn::types::Capability::from(c.as_str()))
                        .collect()
                }))
                .set_role_arn(input.role_arn)
                .set_notification_arns(input.notification_arns)
                .set_deployment_config(deployment_config(input.deployment_config))
                .send()
                .await
                .map_err(service_error)?;
            Ok(CreateChangeSetOutput {
                id: out.id.unwrap_or_default(),
                stack_id: out.stack_id.unwrap_or_default(),
            })
        })
    }

    fn describe_change_set<'a>(
        &'a self,
        change_set_name: &'a str,
        stack_name: &'a str,
        next_token: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ChangeSetDescription, AwsError>> {
        Box::pin(async move {
            let out = self
                .client
                .describe_change_set()
                .change_set_name(change_set_name)
                .stack_name(stack_name)
                .set_next_token(next_token.map(str::to_string))
                .send()
                .await
                .map_err(service_error)?;
            Ok(ChangeSetDescription {
                status: out
                    .status
                    .map(|s| s.as_str().to_string())
                    .unwrap_or_default(),
                status_reason: out.status_reason,
                execution_status: out.execution_status.map(|s| s.as_str().to_string()),
                changes: out
                    .changes
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|c| c.resource_change)
                    .map(|r| ResourceChange {
                        action: r.action.map(|a| a.as_str().to_string()).unwrap_or_default(),
                        logical_resource_id: r.logical_resource_id.unwrap_or_default(),
                        resource_type: r.resource_type.unwrap_or_default(),
                        replacement: r.replacement.map(|x| x.as_str().to_string()),
                    })
                    .collect(),
                next_token: out.next_token,
            })
        })
    }

    fn execute_change_set(
        &self,
        input: ExecuteChangeSetInput,
    ) -> BoxFuture<'_, Result<(), AwsError>> {
        Box::pin(async move {
            self.client
                .execute_change_set()
                .change_set_name(input.change_set_name)
                .stack_name(input.stack_name)
                .set_disable_rollback(input.disable_rollback)
                .send()
                .await
                .map(|_| ())
                .map_err(service_error)
        })
    }

    fn describe_stack_events<'a>(
        &'a self,
        stack_name: &'a str,
        next_token: Option<&'a str>,
    ) -> BoxFuture<'a, Result<StackEventsPage, AwsError>> {
        Box::pin(async move {
            let out = self
                .client
                .describe_stack_events()
                .stack_name(stack_name)
                .set_next_token(next_token.map(str::to_string))
                .send()
                .await
                .map_err(service_error)?;
            Ok(StackEventsPage {
                stack_events: out
                    .stack_events
                    .unwrap_or_default()
                    .into_iter()
                    .map(|e| StackEvent {
                        event_id: e.event_id.unwrap_or_default(),
                        stack_id: e.stack_id.unwrap_or_default(),
                        stack_name: e.stack_name.unwrap_or_default(),
                        logical_resource_id: e.logical_resource_id.unwrap_or_default(),
                        physical_resource_id: e.physical_resource_id.unwrap_or_default(),
                        resource_type: e.resource_type.unwrap_or_default(),
                        timestamp_micros: e.timestamp.as_ref().map(micros).unwrap_or(0),
                        resource_status: e
                            .resource_status
                            .map(|s| s.as_str().to_string())
                            .unwrap_or_default(),
                        resource_status_reason: e.resource_status_reason,
                        detailed_status: e.detailed_status.map(|s| s.as_str().to_string()),
                    })
                    .collect(),
                next_token: out.next_token,
            })
        })
    }

    fn delete_stack(&self, input: DeleteStackInput) -> BoxFuture<'_, Result<(), AwsError>> {
        Box::pin(async move {
            self.client
                .delete_stack()
                .stack_name(input.stack_name)
                .set_retain_resources(Some(input.retain_resources))
                .set_deployment_config(deployment_config(input.deployment_config))
                .send()
                .await
                .map(|_| ())
                .map_err(service_error)
        })
    }

    fn rollback_stack<'a>(&'a self, stack_name: &'a str) -> BoxFuture<'a, Result<(), AwsError>> {
        Box::pin(async move {
            self.client
                .rollback_stack()
                .stack_name(stack_name)
                .send()
                .await
                .map(|_| ())
                .map_err(service_error)
        })
    }

    fn get_template<'a>(
        &'a self,
        stack_name: &'a str,
        stage: &'a str,
        change_set_name: Option<&'a str>,
    ) -> BoxFuture<'a, Result<String, AwsError>> {
        Box::pin(async move {
            let out = self
                .client
                .get_template()
                .stack_name(stack_name)
                .template_stage(cfn::types::TemplateStage::from(stage))
                .set_change_set_name(change_set_name.map(str::to_string))
                .send()
                .await
                .map_err(service_error)?;
            Ok(out.template_body.unwrap_or_default())
        })
    }

    fn list_change_sets<'a>(
        &'a self,
        stack_name: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ChangeSetSummary>, AwsError>> {
        Box::pin(async move {
            let out = self
                .client
                .list_change_sets()
                .stack_name(stack_name)
                .send()
                .await
                .map_err(service_error)?;
            Ok(out
                .summaries
                .unwrap_or_default()
                .into_iter()
                .map(|s| ChangeSetSummary {
                    change_set_name: s.change_set_name.unwrap_or_default(),
                })
                .collect())
        })
    }
}

// ---------------------------------------------------------------------------------------
// ECR

pub struct SdkEcr {
    client: ecr::Client,
}

impl SdkEcr {
    pub fn new(client: ecr::Client) -> Self {
        SdkEcr { client }
    }

    pub fn from_config(config: &aws_config::SdkConfig) -> Self {
        Self::new(ecr::Client::new(config))
    }
}

impl EcrApi for SdkEcr {
    fn get_authorization_token(&self) -> BoxFuture<'_, Result<AuthorizationData, AwsError>> {
        Box::pin(async move {
            let out = self
                .client
                .get_authorization_token()
                .send()
                .await
                .map_err(service_error)?;
            let d = out
                .authorization_data
                .unwrap_or_default()
                .into_iter()
                .next()
                .ok_or_else(|| AwsError::Service {
                    code: "Unknown".into(),
                    message: "GetAuthorizationToken returned no authorizationData".into(),
                })?;
            Ok(AuthorizationData {
                authorization_token: d.authorization_token.unwrap_or_default(),
                proxy_endpoint: d.proxy_endpoint.unwrap_or_default(),
            })
        })
    }

    fn batch_delete_image<'a>(
        &'a self,
        repository: &'a str,
        image_tag: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ImageFailure>, AwsError>> {
        Box::pin(async move {
            let out = self
                .client
                .batch_delete_image()
                .repository_name(repository)
                .image_ids(
                    ecr::types::ImageIdentifier::builder()
                        .image_tag(image_tag)
                        .build(),
                )
                .send()
                .await
                .map_err(service_error)?;
            Ok(out
                .failures
                .unwrap_or_default()
                .into_iter()
                .map(|f| ImageFailure {
                    failure_code: f
                        .failure_code
                        .map(|c| c.as_str().to_string())
                        .unwrap_or_default(),
                    failure_reason: f.failure_reason.unwrap_or_default(),
                })
                .collect())
        })
    }

    fn delete_repository<'a>(&'a self, repository: &'a str) -> BoxFuture<'a, Result<(), AwsError>> {
        Box::pin(async move {
            self.client
                .delete_repository()
                .repository_name(repository)
                .force(true)
                .send()
                .await
                .map(|_| ())
                .map_err(service_error)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_smithy_mocks::{mock, mock_client};

    #[tokio::test]
    async fn s3_put_maps_encryption_and_metadata() {
        let rule = mock!(s3::Client::put_object)
            .match_requests(|r| {
                r.bucket() == Some("b")
                    && r.key() == Some("p/k")
                    && r.server_side_encryption() == Some(&s3::types::ServerSideEncryption::AwsKms)
                    && r.ssekms_key_id() == Some("alias/k")
                    && r.metadata().and_then(|m| m.get("a")).map(String::as_str) == Some("1")
            })
            .then_output(|| {
                s3::operation::put_object::PutObjectOutput::builder()
                    .version_id("v7")
                    .build()
            });
        let client = mock_client!(aws_sdk_s3, [&rule]);
        let api = SdkS3::new(client, "eu-west-1");
        let out = api
            .put_object(PutObjectRequest {
                bucket: "b".into(),
                key: "p/k".into(),
                body: b"x".to_vec(),
                server_side_encryption: "aws:kms".into(),
                sse_kms_key_id: Some("alias/k".into()),
                metadata: Some([("a".to_string(), "1".to_string())].into_iter().collect()),
            })
            .await
            .unwrap();
        assert_eq!(out.version_id.as_deref(), Some("v7"));
        assert_eq!(rule.num_calls(), 1);
        assert_eq!(api.endpoint_url(), "https://s3.eu-west-1.amazonaws.com");
    }

    #[tokio::test]
    async fn cfn_errors_keep_code_and_message() {
        let rule = mock!(cfn::Client::describe_stacks).then_error(|| {
            cfn::operation::describe_stacks::DescribeStacksError::generic(
                cfn::error::ErrorMetadata::builder()
                    .code("ValidationError")
                    .message("Stack with id nope does not exist")
                    .build(),
            )
        });
        let api = SdkCloudFormation::new(mock_client!(aws_sdk_cloudformation, [&rule]));
        let e = api.describe_stacks("nope").await.unwrap_err();
        assert_eq!(
            e,
            AwsError::Service {
                code: "ValidationError".into(),
                message: "Stack with id nope does not exist".into()
            }
        );
    }

    #[tokio::test]
    async fn cfn_change_set_and_events_mapping() {
        let create = mock!(cfn::Client::create_change_set)
            .match_requests(|r| {
                r.change_set_type() == Some(&cfn::types::ChangeSetType::Create)
                    && r.capabilities() == [cfn::types::Capability::CapabilityIam]
                    && r.parameters().len() == 1
                    && r.parameters()[0].use_previous_value() == Some(true)
                    && r.deployment_config().and_then(|d| d.mode())
                        == Some(&cfn::types::DeploymentConfigMode::from("EXPRESS"))
                    && r.template_url() == Some("https://s3.us-east-1.amazonaws.com/b/k.template")
            })
            .then_output(|| {
                cfn::operation::create_change_set::CreateChangeSetOutput::builder()
                    .id("cs-arn")
                    .stack_id("stack-arn")
                    .build()
            });
        let events = mock!(cfn::Client::describe_stack_events).then_output(|| {
            cfn::operation::describe_stack_events::DescribeStackEventsOutput::builder()
                .stack_events(
                    cfn::types::StackEvent::builder()
                        .event_id("e1")
                        .stack_id("stack-arn")
                        .stack_name("s")
                        .logical_resource_id("s")
                        .physical_resource_id("stack-arn")
                        .resource_type("AWS::CloudFormation::Stack")
                        .timestamp(cfn::primitives::DateTime::from_secs_and_nanos(
                            1_700_000_000,
                            123_456_000,
                        ))
                        .resource_status(cfn::types::ResourceStatus::CreateComplete)
                        .build(),
                )
                .build()
        });
        let api = SdkCloudFormation::new(mock_client!(aws_sdk_cloudformation, [&create, &events]));
        let out = api
            .create_change_set(CreateChangeSetInput {
                change_set_name: "samcli-deploy1".into(),
                stack_name: "s".into(),
                template_url: Some("https://s3.us-east-1.amazonaws.com/b/k.template".into()),
                change_set_type: "CREATE".into(),
                parameters: vec![sam_common::aws::cloudformation::Parameter {
                    parameter_key: "P".into(),
                    parameter_value: None,
                    use_previous_value: Some(true),
                }],
                capabilities: Some(vec!["CAPABILITY_IAM".into()]),
                deployment_config: Some(DeploymentConfig {
                    mode: "EXPRESS".into(),
                    disable_rollback: None,
                }),
                ..CreateChangeSetInput::default()
            })
            .await
            .unwrap();
        assert_eq!(out.id, "cs-arn");
        let page = api.describe_stack_events("s", None).await.unwrap();
        let e = &page.stack_events[0];
        assert_eq!(e.timestamp_micros, 1_700_000_000_123_456);
        assert_eq!(e.resource_status, "CREATE_COMPLETE");
    }

    #[tokio::test]
    async fn ecr_failures_are_mapped() {
        let rule = mock!(ecr::Client::batch_delete_image)
            .match_requests(|r| {
                r.repository_name() == Some("repo") && r.image_ids()[0].image_tag() == Some("t")
            })
            .then_output(|| {
                ecr::operation::batch_delete_image::BatchDeleteImageOutput::builder()
                    .failures(
                        ecr::types::ImageFailure::builder()
                            .failure_code(ecr::types::ImageFailureCode::ImageNotFound)
                            .failure_reason("Requested image not found")
                            .build(),
                    )
                    .build()
            });
        let api = SdkEcr::new(mock_client!(aws_sdk_ecr, [&rule]));
        let f = api.batch_delete_image("repo", "t").await.unwrap();
        assert_eq!(f[0].failure_code, "ImageNotFound");
    }
}
