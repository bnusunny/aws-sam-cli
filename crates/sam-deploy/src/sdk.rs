//! aws-sdk-rust implementations of the `sam_common::aws::{s3, cloudformation, ecr}` traits
//! and of [`crate::uploaders::SignerApi`] (AWS Signer):
//! what the CLI wires in for real use, and the SDK calls sam-cli makes itself (STS, Lambda
//! layers, the pipeline bootstrap stack, EventBridge Schemas). Each method maps the trait's
//! request to one SDK call and the response (or service error code/message) back. Nothing
//! in sam-rs's tests builds these against a real endpoint: the unit tests below use
//! `aws-smithy-mocks` clients, which answer in-process.

use std::collections::HashMap;

use aws_sdk_cloudformation as cfn;
use aws_sdk_ecr as ecr;
use aws_sdk_s3 as s3;
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_signer as signer;

use sam_common::aws::cloudformation::{
    ChangeSetDescription, ChangeSetSummary, CloudFormationApi, CreateChangeSetInput,
    CreateChangeSetOutput, DeleteStackInput, DeploymentConfig, ExecuteChangeSetInput,
    ResourceChange, Stack, StackEvent, StackEventsPage, StackOutput, Tag,
};
use sam_common::aws::ecr::{AuthorizationData, EcrApi, ImageFailure};
use sam_common::aws::s3::{s3_endpoint_url, BoxFuture, PutObjectOutput, PutObjectRequest, S3Api};
use sam_common::aws::AwsError;

use aws_credential_types::provider::error::CredentialsError;

use crate::uploaders::{SignerApi, SigningJob, SigningProfile};

/// `.map_err(sdk_error(url))`: see [`map_sdk_error`].
fn sdk_error<E, R>(url: &str) -> impl FnOnce(SdkError<E, R>) -> AwsError + '_
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
    R: std::fmt::Debug + Send + Sync + 'static,
{
    move |e| map_sdk_error(e, url)
}

/// SDK error -> `AwsError`, worded as botocore words the same failure. A service
/// response is `Service { code, message }` (botocore `ClientError`; code `Unknown` when
/// the service sent none). Anything else is `Client(<botocore message>)`:
/// no credentials -> `NoCredentialsError`, a refused/unreachable connection ->
/// `EndpointConnectionError`, timeouts -> `ConnectTimeoutError` / `ReadTimeoutError`,
/// with `url` as the request URL botocore would print. Every SDK crate re-exports the
/// same `SdkError`.
pub(crate) fn map_sdk_error<E, R>(e: SdkError<E, R>, url: &str) -> AwsError
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
    R: std::fmt::Debug + Send + Sync + 'static,
{
    let context = || aws_sdk_s3::error::DisplayErrorContext(&e).to_string();
    match &e {
        SdkError::ServiceError(_) => AwsError::Service {
            code: e.code().unwrap_or("Unknown").to_string(),
            message: e.message().map(str::to_string).unwrap_or_else(context),
        },
        SdkError::DispatchFailure(d) => {
            if let Some(c) = d.as_connector_error() {
                if credentials_not_loaded(c) {
                    return AwsError::Client("Unable to locate credentials".into());
                }
                if c.is_timeout() {
                    return AwsError::Client(format!("Connect timeout on endpoint URL: \"{url}\""));
                }
                if c.is_io() {
                    return AwsError::Client(format!(
                        "Could not connect to the endpoint URL: \"{url}\""
                    ));
                }
            }
            AwsError::Client(context())
        }
        SdkError::TimeoutError(_) => {
            AwsError::Client(format!("Read timeout on endpoint URL: \"{url}\""))
        }
        _ => AwsError::Client(context()),
    }
}

/// The default chain found no credentials (botocore: `Unable to locate credentials`).
fn credentials_not_loaded(e: &(dyn std::error::Error + 'static)) -> bool {
    let mut cur = Some(e);
    while let Some(err) = cur {
        if matches!(
            err.downcast_ref::<CredentialsError>(),
            Some(CredentialsError::CredentialsNotLoaded(_))
        ) {
            return true;
        }
        cur = err.source();
    }
    false
}

/// `botocore.utils.percent_encode(s, safe="/~")`: RFC 3986 unreserved bytes and `/`
/// stay, every other UTF-8 byte becomes `%XX`.
fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// `<scheme>://<host>/` of a regional service endpoint, as botocore builds request URLs
/// for query/JSON protocols (`POST /`).
fn service_url(prefix: &str, region: Option<&str>) -> String {
    let region = region.unwrap_or("us-east-1");
    let suffix = if region.starts_with("cn-") {
        "amazonaws.com.cn"
    } else {
        "amazonaws.com"
    };
    format!("https://{prefix}.{region}.{suffix}/")
}

/// Load the shared SDK config the way the CLI resolves `--region` / `--profile`
/// (environment, profile files, SSO, IMDS). Only the CLI calls this.
pub async fn load_config(region: Option<String>, profile: Option<String>) -> aws_config::SdkConfig {
    let mut loader = aws_config::defaults(aws_config::BehaviorVersion::latest());
    if let Some(r) = region {
        loader = loader.region(aws_config::Region::new(r));
    }
    if let Some(p) = profile {
        // botocore drops the environment provider when a profile is explicit: credentials
        // come from that profile only (static keys, assume-role, SSO, process), never from
        // the environment. The CLI has already checked that the profile exists.
        let creds = aws_config::profile::ProfileFileCredentialsProvider::builder()
            .profile_name(&p)
            .build();
        loader = loader.profile_name(p).credentials_provider(creds);
    }
    loader.load().await
}

// ---------------------------------------------------------------------------------------
// S3

pub struct SdkS3 {
    client: s3::Client,
    endpoint: String,
    region: String,
}

impl SdkS3 {
    pub fn new(client: s3::Client, region: &str) -> Self {
        SdkS3 {
            client,
            endpoint: s3_endpoint_url(region),
            region: region.to_string(),
        }
    }

    /// The virtual-hosted object URL botocore requests (and prints in
    /// `EndpointConnectionError`); us-east-1 uses the legacy global host, the key is
    /// percent-encoded with `/` and `~` kept (checked against botocore, offline).
    // shortcut: botocore switches to path style for bucket names that are not valid DNS
    // labels; only error text uses this URL.
    fn object_url(&self, bucket: &str, key: &str) -> String {
        let key = percent_encode(key);
        match self.region.as_str() {
            "us-east-1" => format!("https://{bucket}.s3.amazonaws.com/{key}"),
            r => {
                let host = s3_endpoint_url(r);
                let host = host.trim_start_matches("https://");
                format!("https://{bucket}.{host}/{key}")
            }
        }
    }

    pub fn from_config(config: &aws_config::SdkConfig) -> Self {
        let region = config
            .region()
            .map(|r| r.to_string())
            .unwrap_or_else(|| "us-east-1".into());
        let mut api = Self::new(s3::Client::new(config), &region);
        // botocore's `s3.meta.endpoint_url` is the configured endpoint override
        // (`AWS_ENDPOINT_URL`, `endpoint_url` in the profile) when there is one: packaged
        // template URLs (`to_path_style_s3_url`) are built on it.
        if let Some(e) = config.endpoint_url() {
            api.endpoint = e.trim_end_matches('/').to_owned();
        }
        api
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
                .map_err(sdk_error(&self.object_url(bucket, key)))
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
            let url = self.object_url(&request.bucket, &request.key);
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
                .map_err(sdk_error(&url))?;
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
                .map_err(sdk_error(&self.object_url(bucket, key)))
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
                .map_err(sdk_error(&format!(
                    "{}?list-type=2&prefix={}&encoding-type=url",
                    self.object_url(bucket, ""),
                    percent_encode(prefix).replace('/', "%2F")
                )))?;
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
                .map_err(sdk_error(&format!(
                    "{}?tagging",
                    self.object_url(bucket, key)
                )))?;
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
    endpoint: String,
}

impl SdkCloudFormation {
    pub fn new(client: cfn::Client) -> Self {
        let endpoint = service_url(
            "cloudformation",
            client.config().region().map(|r| r.as_ref()),
        );
        SdkCloudFormation { client, endpoint }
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
                .map_err(sdk_error(&self.endpoint))?;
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
                .map_err(sdk_error(&self.endpoint))?;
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
                .map_err(sdk_error(&self.endpoint))?;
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
                .map_err(sdk_error(&self.endpoint))?;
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
                .map_err(sdk_error(&self.endpoint))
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
                .map_err(sdk_error(&self.endpoint))?;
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
                .map_err(sdk_error(&self.endpoint))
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
                .map_err(sdk_error(&self.endpoint))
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
                .map_err(sdk_error(&self.endpoint))?;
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
                .map_err(sdk_error(&self.endpoint))?;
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

fn capabilities(caps: &[String]) -> Option<Vec<cfn::types::Capability>> {
    Some(
        caps.iter()
            .map(|c| cfn::types::Capability::from(c.as_str()))
            .collect(),
    )
}

impl crate::companion_stack::CompanionStackApi for SdkCloudFormation {
    fn create_stack<'a>(
        &'a self,
        stack_name: &'a str,
        template_url: &'a str,
        caps: &'a [String],
    ) -> BoxFuture<'a, Result<(), AwsError>> {
        Box::pin(async move {
            self.client
                .create_stack()
                .stack_name(stack_name)
                .template_url(template_url)
                .set_capabilities(capabilities(caps))
                .send()
                .await
                .map(|_| ())
                .map_err(sdk_error(&self.endpoint))
        })
    }

    fn update_stack<'a>(
        &'a self,
        stack_name: &'a str,
        template_url: &'a str,
        caps: &'a [String],
    ) -> BoxFuture<'a, Result<(), AwsError>> {
        Box::pin(async move {
            self.client
                .update_stack()
                .stack_name(stack_name)
                .template_url(template_url)
                .set_capabilities(capabilities(caps))
                .send()
                .await
                .map(|_| ())
                .map_err(sdk_error(&self.endpoint))
        })
    }

    fn list_stack_resources<'a>(
        &'a self,
        stack_name: &'a str,
    ) -> BoxFuture<'a, Result<Vec<crate::companion_stack::StackResourceSummary>, AwsError>> {
        Box::pin(async move {
            let mut out = Vec::new();
            let mut token: Option<String> = None;
            loop {
                let page = self
                    .client
                    .list_stack_resources()
                    .stack_name(stack_name)
                    .set_next_token(token.take())
                    .send()
                    .await
                    .map_err(sdk_error(&self.endpoint))?;
                for r in page.stack_resource_summaries.unwrap_or_default() {
                    out.push(crate::companion_stack::StackResourceSummary {
                        logical_resource_id: r.logical_resource_id.unwrap_or_default(),
                        physical_resource_id: r.physical_resource_id.unwrap_or_default(),
                        resource_type: r.resource_type.unwrap_or_default(),
                    });
                }
                match page.next_token {
                    Some(t) if !t.is_empty() => token = Some(t),
                    _ => return Ok(out),
                }
            }
        })
    }
}

// ---------------------------------------------------------------------------------------
// AWS Signer

pub struct SdkSigner {
    client: signer::Client,
    endpoint: String,
}

impl SdkSigner {
    pub fn new(client: signer::Client) -> Self {
        let endpoint = service_url("signer", client.config().region().map(|r| r.as_ref()));
        SdkSigner { client, endpoint }
    }

    pub fn from_config(config: &aws_config::SdkConfig) -> Self {
        Self::new(signer::Client::new(config))
    }
}

impl SignerApi for SdkSigner {
    fn start_signing_job<'a>(
        &'a self,
        profile: &'a SigningProfile,
        bucket: &'a str,
        key: &'a str,
        version: &'a str,
        target_prefix: &'a str,
    ) -> BoxFuture<'a, Result<String, AwsError>> {
        Box::pin(async move {
            let source = signer::types::S3Source::builder()
                .bucket_name(bucket)
                .key(key)
                .version(version)
                .build()
                .map_err(|e| AwsError::Client(e.to_string()))?;
            let destination = signer::types::S3Destination::builder()
                .bucket_name(bucket)
                .prefix(target_prefix)
                .build();
            // `start_signing_job` takes no default owner: only send a non-empty one.
            let out = self
                .client
                .start_signing_job()
                .source(signer::types::Source::builder().s3(source).build())
                .destination(
                    signer::types::Destination::builder()
                        .s3(destination)
                        .build(),
                )
                .profile_name(&profile.profile_name)
                .set_profile_owner(profile.profile_owner.clone().filter(|o| !o.is_empty()))
                .send()
                .await
                .map_err(sdk_error(&format!("{}signing-jobs", self.endpoint)))?;
            Ok(out.job_id.unwrap_or_default())
        })
    }

    fn describe_signing_job<'a>(
        &'a self,
        job_id: &'a str,
    ) -> BoxFuture<'a, Result<SigningJob, AwsError>> {
        Box::pin(async move {
            let out = self
                .client
                .describe_signing_job()
                .job_id(job_id)
                .send()
                .await
                .map_err(sdk_error(&format!(
                    "{}signing-jobs/{}",
                    self.endpoint,
                    percent_encode(job_id)
                )))?;
            let signed = out.signed_object().and_then(|o| o.s3());
            Ok(SigningJob {
                status: out
                    .status()
                    .map(|s| s.as_str().to_string())
                    .unwrap_or_default(),
                status_reason: out.status_reason().map(str::to_string),
                signed_bucket: signed.and_then(|s| s.bucket_name()).map(str::to_string),
                signed_key: signed.and_then(|s| s.key()).map(str::to_string),
            })
        })
    }
}

// ---------------------------------------------------------------------------------------
// ECR

pub struct SdkEcr {
    client: ecr::Client,
    endpoint: String,
}

impl SdkEcr {
    pub fn new(client: ecr::Client) -> Self {
        let endpoint = service_url("api.ecr", client.config().region().map(|r| r.as_ref()));
        SdkEcr { client, endpoint }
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
                .map_err(sdk_error(&self.endpoint))?;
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
                .map_err(sdk_error(&self.endpoint))?;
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
                .map_err(sdk_error(&self.endpoint))
        })
    }
}

// ---------------------------------------------------------------------------------------
// The CLI's own calls: STS GetCallerIdentity, the session's credentials, Lambda
// GetLayerVersion (layers referenced by ARN in sam local), the `sam pipeline bootstrap`
// stage stack (CloudFormation, IAM, Secrets Manager) and EventBridge Schemas (`sam init`).
// sam-cli reaches the SDK only through these; the messages are the command's own.

/// A failed STS `GetCallerIdentity`: the service error (`Service { code, message }`, or
/// `Client(<SDK error text>)` when there is no service code) and the SDK error's `Debug`
/// text for the caller's debug log.
#[derive(Debug)]
pub struct CallerIdentityError {
    pub error: AwsError,
    pub debug: String,
}

/// STS `GetCallerIdentity` through the session (honouring `AWS_ENDPOINT_URL`): the
/// response's `Account`.
pub async fn caller_account(
    region: Option<String>,
    profile: Option<String>,
) -> Result<Option<String>, CallerIdentityError> {
    let cfg = load_config(region, profile).await;
    match aws_sdk_sts::Client::new(&cfg)
        .get_caller_identity()
        .send()
        .await
    {
        Ok(out) => Ok(out.account().map(str::to_owned)),
        Err(e) => Err(CallerIdentityError {
            debug: format!("{e:?}"),
            error: match e.code() {
                Some(code) => AwsError::Service {
                    code: code.to_owned(),
                    message: e.message().unwrap_or_default().to_owned(),
                },
                None => AwsError::Client(e.to_string()),
            },
        }),
    }
}

/// The session's credentials and region, as boto3 `Session.get_credentials()` hands them
/// to `sam local`'s containers. `Debug` masks the key id, secret and token (r24 F05).
#[derive(Clone, PartialEq, Eq)]
pub struct SessionCredentials {
    pub region: Option<String>,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

impl std::fmt::Debug for SessionCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionCredentials")
            .field("region", &self.region)
            .field("access_key_id", &"*****")
            .field("secret_access_key", &"*****")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "*****"),
            )
            .finish()
    }
}

/// The credential chain's credentials for `--region` / `--profile`; `None` when the chain
/// has none or fails.
pub async fn session_credentials(
    region: Option<String>,
    profile: Option<String>,
) -> Option<SessionCredentials> {
    use aws_credential_types::provider::ProvideCredentials;
    let cfg = load_config(region, profile).await;
    let provider = cfg.credentials_provider()?;
    let creds = provider.provide_credentials().await.ok()?;
    Some(SessionCredentials {
        region: cfg.region().map(|r| r.to_string()),
        access_key_id: creds.access_key_id().to_owned(),
        secret_access_key: creds.secret_access_key().to_owned(),
        session_token: creds.session_token().map(str::to_owned),
    })
}

/// `LayerDownloader._fetch_layer_uri`: Lambda `GetLayerVersion` through the session
/// (honouring `AWS_ENDPOINT_URL`), the layer's `Content.Location`. The error is upstream's
/// message for the failures it names.
pub async fn layer_version_location(
    region: Option<String>,
    profile: Option<String>,
    layer_arn: &str,
    version: i64,
) -> Result<String, String> {
    use aws_sdk_lambda::error::ProvideErrorMetadata;
    let cfg = load_config(region, profile).await;
    if cfg.credentials_provider().is_none() {
        return Err("Layers require credentials to download the layers locally.".into());
    }
    let out = aws_sdk_lambda::Client::new(&cfg)
        .get_layer_version()
        .layer_name(layer_arn)
        .version_number(version)
        .send()
        .await;
    match out {
        Ok(o) => Ok(o
            .content()
            .and_then(|c| c.location())
            .unwrap_or_default()
            .to_owned()),
        Err(e) => Err(match e.code() {
            Some("AccessDeniedException") => "Credentials provided are missing lambda:Getlayerversion policy that is needed to download the layer or you do not have permission to download the layer".into(),
            Some("ResourceNotFoundException") => format!("{layer_arn}:{version} was not found."),
            Some(code) => format!(
                "An error occurred ({code}) when calling the GetLayerVersion operation: {}",
                e.message().unwrap_or_default()
            ),
            // Upstream maps only `NoCredentialsError`; the SDK reports a credentials
            // failure as a dispatch failure, so look for it in the source chain and
            // let a connection error through with its cause.
            None if caused_by_credentials(&e) => {
                "Layers require credentials to download the layers locally.".into()
            }
            None => format!("GetLayerVersion failed: {}", error_chain(&e)),
        }),
    }
}

fn caused_by_credentials(e: &(dyn std::error::Error + 'static)) -> bool {
    let mut cur = Some(e);
    while let Some(x) = cur {
        if x.is::<CredentialsError>() {
            return true;
        }
        cur = x.source();
    }
    false
}

/// `e: cause: cause …`, as the SDK's `Display` names only the outermost kind.
fn error_chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut out = e.to_string();
    let mut cur = e.source();
    while let Some(x) = cur {
        out.push_str(": ");
        out.push_str(&x.to_string());
        cur = x.source();
    }
    out
}

/// `sam pipeline bootstrap`'s stage resources: one SDK config (`--region` / `--profile`)
/// for the OIDC provider check and the stage stack.
pub struct PipelineStage {
    cfg: aws_config::SdkConfig,
}

impl PipelineStage {
    pub async fn new(region: Option<String>, profile: Option<String>) -> Self {
        Self {
            cfg: load_config(region, profile).await,
        }
    }

    /// `_should_create_new_provider`: no IAM OIDC provider for `url` yet, or one this
    /// stage's stack does not own. The error is the command's message.
    pub async fn should_create_new_oidc_provider(
        &self,
        url: &str,
        stack_name: &str,
    ) -> Result<bool, String> {
        let iam = aws_sdk_iam::Client::new(&self.cfg);
        let cfn = aws_sdk_cloudformation::Client::new(&self.cfg);
        let providers = iam
            .list_open_id_connect_providers()
            .send()
            .await
            .map_err(|e| pipeline_sdk_error("ListOpenIDConnectProviders", &e))?;
        let url = url.replace("https://", "");
        for p in providers.open_id_connect_provider_list() {
            if p.arn().unwrap_or("").contains(&url) {
                return match cfn
                    .describe_stack_resource()
                    .stack_name(stack_name)
                    .logical_resource_id("OidcProvider")
                    .send()
                    .await
                {
                    Ok(r) => Ok(r
                        .stack_resource_detail()
                        .and_then(|d| d.physical_resource_id())
                        .unwrap_or("")
                        .contains(&url)),
                    Err(e) => {
                        let msg = pipeline_sdk_error("DescribeStackResource", &e);
                        if msg.contains("does not exist") {
                            Ok(false)
                        } else {
                            Err(msg)
                        }
                    }
                };
            }
        }
        Ok(true)
    }

    /// Creates or updates the stage stack from `template_body` with `params`, then its
    /// outputs (`managed_cloudformation_stack.update_stack`). `echo` prints the progress
    /// lines; the error is the command's message.
    pub async fn update_stack(
        &self,
        stack_name: &str,
        template_body: &str,
        params: &[(&str, String)],
        echo: &(dyn Fn(&str) + Sync),
    ) -> Result<Vec<(String, String)>, String> {
        let cfn = aws_sdk_cloudformation::Client::new(&self.cfg);
        update_pipeline_stack(&cfn, stack_name, template_body, params, echo).await
    }
}

/// The pipeline user's access key pair from its Secrets Manager secret (a fresh session
/// for `--region` / `--profile`). The error is the command's message.
pub async fn pipeline_user_secret(
    region: Option<String>,
    profile: Option<String>,
    id: &str,
) -> Result<(String, String), String> {
    let cfg = load_config(region, profile).await;
    let sm = aws_sdk_secretsmanager::Client::new(&cfg);
    let r = sm
        .get_secret_value()
        .secret_id(id)
        .send()
        .await
        .map_err(|e| pipeline_sdk_error("GetSecretValue", &e))?;
    let v: serde_json::Value =
        serde_json::from_str(r.secret_string().unwrap_or("")).map_err(|e| e.to_string())?;
    let g = |k: &str| v[k].as_str().unwrap_or("").to_owned();
    Ok((g("aws_access_key_id"), g("aws_secret_access_key")))
}

/// `str(ClientError)` of an SDK call, else the innermost cause's text (`sam pipeline
/// bootstrap`'s wording).
fn pipeline_sdk_error<E, R>(op: &str, e: &SdkError<E, R>) -> String
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
    R: std::fmt::Debug,
{
    match (e.code(), e.message()) {
        (Some(code), msg) => format!(
            "An error occurred ({code}) when calling the {op} operation: {}",
            msg.unwrap_or("")
        ),
        _ => {
            let mut s = e.to_string();
            let mut src = std::error::Error::source(e);
            while let Some(x) = src {
                s = x.to_string();
                src = x.source();
            }
            s
        }
    }
}

/// `managed_cloudformation_stack.update_stack` -> stack outputs. `echo` prints the
/// progress lines; an error is the command's message.
async fn update_pipeline_stack(
    cfn: &aws_sdk_cloudformation::Client,
    stack_name: &str,
    template_body: &str,
    params: &[(&str, String)],
    echo: &(dyn Fn(&str) + Sync),
) -> Result<Vec<(String, String)>, String> {
    use aws_sdk_cloudformation::types::{Capability, ChangeSetType, Parameter, Tag};
    let parameters: Vec<Parameter> = params
        .iter()
        .map(|(k, v)| {
            Parameter::builder()
                .parameter_key(*k)
                .parameter_value(v)
                .build()
        })
        .collect();
    let tag = Tag::builder()
        .key("ManagedStackSource")
        .value("AwsSamCli")
        .build();
    let managed = |e: String| format!("Failed to create managed resources: {e}");

    if cfn
        .describe_stacks()
        .stack_name(stack_name)
        .send()
        .await
        .is_ok()
    {
        echo("\tUpdating the required resources...");
        let updated = cfn
            .update_stack()
            .stack_name(stack_name)
            .template_body(template_body)
            .tags(tag.clone())
            .capabilities(Capability::CapabilityIam)
            .capabilities(Capability::CapabilityAutoExpand)
            .set_parameters(Some(parameters.clone()))
            .send()
            .await;
        if let Ok(r) = updated {
            let id = r.stack_id().unwrap_or(stack_name).to_owned();
            wait_stack(
                cfn,
                &id,
                "StackUpdateComplete",
                "UPDATE_COMPLETE",
                &[
                    "UPDATE_FAILED",
                    "UPDATE_ROLLBACK_FAILED",
                    "UPDATE_ROLLBACK_COMPLETE",
                ],
            )
            .await?;
            let stack = describe(cfn, stack_name).await?;
            echo("\tSuccessfully updated!");
            return sanity(&stack, stack_name);
        }
        // A ClientError (e.g. "No updates are to be performed") falls through to create.
    }
    echo("\tCreating the required resources...");
    let create = async {
        let r = cfn
            .create_change_set()
            .stack_name(stack_name)
            .template_body(template_body)
            .tags(tag)
            .change_set_type(ChangeSetType::Create)
            .change_set_name("InitialCreation")
            .capabilities(Capability::CapabilityIam)
            .set_parameters(Some(parameters))
            .send()
            .await
            .map_err(|e| pipeline_sdk_error("CreateChangeSet", &e))?;
        let stack_id = r.stack_id().unwrap_or(stack_name).to_owned();
        wait_change_set(cfn, stack_name, "InitialCreation").await?;
        cfn.execute_change_set()
            .change_set_name("InitialCreation")
            .stack_name(stack_name)
            .send()
            .await
            .map_err(|e| pipeline_sdk_error("ExecuteChangeSet", &e))?;
        wait_stack(
            cfn,
            &stack_id,
            "StackCreateComplete",
            "CREATE_COMPLETE",
            &[
                "CREATE_FAILED",
                "DELETE_COMPLETE",
                "DELETE_FAILED",
                "ROLLBACK_FAILED",
                "ROLLBACK_COMPLETE",
            ],
        )
        .await?;
        let stack = describe(cfn, stack_name).await?;
        echo("\tSuccessfully created!");
        Ok::<_, String>(stack)
    };
    let stack = create.await.map_err(managed)?;
    sanity(&stack, stack_name)
}

async fn describe(
    cfn: &aws_sdk_cloudformation::Client,
    name: &str,
) -> Result<aws_sdk_cloudformation::types::Stack, String> {
    let r = cfn
        .describe_stacks()
        .stack_name(name)
        .send()
        .await
        .map_err(|e| pipeline_sdk_error("DescribeStacks", &e))?;
    r.stacks()
        .first()
        .cloned()
        .ok_or_else(|| format!("Stack {name} not found"))
}

/// botocore's stack waiters (delay 15 s, 60 attempts).
async fn wait_stack(
    cfn: &aws_sdk_cloudformation::Client,
    id: &str,
    waiter: &str,
    success: &str,
    failure: &[&str],
) -> Result<(), String> {
    for attempt in 0..60 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(15)).await;
        }
        match cfn.describe_stacks().stack_name(id).send().await {
            Ok(r) => {
                let statuses: Vec<&str> = r
                    .stacks()
                    .iter()
                    .filter_map(|s| s.stack_status().map(|x| x.as_str()))
                    .collect();
                if !statuses.is_empty() && statuses.iter().all(|s| *s == success) {
                    return Ok(());
                }
                if let Some(s) = statuses.iter().find(|s| failure.contains(s)) {
                    return Err(format!("Waiter {waiter} failed: Waiter encountered a terminal failure state: For expression \"Stacks[].StackStatus\" we matched expected path: \"{s}\" at least once"));
                }
            }
            Err(e) if e.code() == Some("ValidationError") => {
                return Err(format!(
                    "Waiter {waiter} failed: Waiter encountered a terminal failure state: Matched expected service error code: ValidationError"
                ))
            }
            Err(e) => return Err(pipeline_sdk_error("DescribeStacks", &e)),
        }
    }
    Err(format!("Waiter {waiter} failed: Max attempts exceeded"))
}

async fn wait_change_set(
    cfn: &aws_sdk_cloudformation::Client,
    stack: &str,
    name: &str,
) -> Result<(), String> {
    for attempt in 0..60 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(15)).await;
        }
        match cfn
            .describe_change_set()
            .stack_name(stack)
            .change_set_name(name)
            .send()
            .await
        {
            Ok(r) => match r.status().map(|s| s.as_str()) {
                Some("CREATE_COMPLETE") => return Ok(()),
                Some("FAILED") => return Err("Waiter ChangeSetCreateComplete failed: Waiter encountered a terminal failure state: For expression \"Status\" we matched expected path: \"FAILED\"".into()),
                _ => {}
            },
            Err(e) if e.code() == Some("ValidationError") => {
                return Err("Waiter ChangeSetCreateComplete failed: Waiter encountered a terminal failure state: Matched expected service error code: ValidationError".into())
            }
            Err(e) => return Err(pipeline_sdk_error("DescribeChangeSet", &e)),
        }
    }
    Err("Waiter ChangeSetCreateComplete failed: Max attempts exceeded".into())
}

/// `_check_sanity_of_stack`, then the outputs.
fn sanity(
    stack: &aws_sdk_cloudformation::types::Stack,
    name: &str,
) -> Result<Vec<(String, String)>, String> {
    let tags = stack.tags.as_ref();
    let outputs = stack.outputs.as_ref();
    let (Some(tags), Some(outputs)) = (tags, outputs) else {
        return Err(format!(
            "Stack {name} is missing Tags and/or Outputs information and therefore not in a healthy state (Current state:{}). Failing as the stack was likely not created by the AWS SAM CLI",
            stack.stack_status().map(|s| s.as_str()).unwrap_or("None")
        ));
    };
    match tags.iter().find(|t| t.key() == Some("ManagedStackSource")) {
        Some(t) if t.value() != Some("AwsSamCli") => {
            return Err(format!(
                "Stack {name} ManagedStackSource tag shows {} which does not match the AWS SAM CLI generated tag value of AwsSamCli. Failing as the stack was likely not created by the AWS SAM CLI.",
                t.value().unwrap_or("")
            ))
        }
        Some(_) => {}
        None => {
            return Err(format!(
                "Stack  {name} exists, but the ManagedStackSource tag is missing. Failing as the stack was likely not created by the AWS SAM CLI."
            ))
        }
    }
    Ok(outputs
        .iter()
        .map(|o| {
            (
                o.output_key().unwrap_or("").to_owned(),
                o.output_value().unwrap_or("").to_owned(),
            )
        })
        .collect())
}

/// A Schemas API failure as `sam init` reports it: botocore's `ClientError` (code `Unknown`
/// when the service sent none) or a connection failure (dispatch or timeout).
#[derive(Debug)]
pub enum SchemasError {
    Client { code: String, message: String },
    Connection,
}

impl<E: ProvideErrorMetadata, R> From<SdkError<E, R>> for SchemasError {
    fn from(e: SdkError<E, R>) -> Self {
        match &e {
            SdkError::DispatchFailure(_) | SdkError::TimeoutError(_) => SchemasError::Connection,
            _ => SchemasError::Client {
                code: e.code().unwrap_or("Unknown").to_owned(),
                message: e.message().unwrap_or_default().to_owned(),
            },
        }
    }
}

/// The EventBridge Schemas calls of `sam init` (`SchemasApiCaller`).
pub struct SdkSchemas {
    client: aws_sdk_schemas::Client,
}

impl SdkSchemas {
    pub async fn new(region: Option<String>, profile: Option<String>) -> Self {
        Self {
            client: aws_sdk_schemas::Client::new(&load_config(region, profile).await),
        }
    }

    /// `ListRegistries`: one page of registry names and the next token.
    pub async fn list_registries(
        &self,
        limit: i32,
        next_token: Option<String>,
    ) -> Result<(Vec<String>, Option<String>), SchemasError> {
        let out = self
            .client
            .list_registries()
            .limit(limit)
            .set_next_token(next_token)
            .send()
            .await?;
        let names = out
            .registries()
            .iter()
            .filter_map(|r| r.registry_name().map(str::to_owned))
            .collect();
        Ok((names, out.next_token().map(str::to_owned)))
    }

    /// `ListSchemas`: one page of schema names and the next token.
    pub async fn list_schemas(
        &self,
        registry: &str,
        limit: i32,
        next_token: Option<String>,
    ) -> Result<(Vec<String>, Option<String>), SchemasError> {
        let out = self
            .client
            .list_schemas()
            .registry_name(registry)
            .limit(limit)
            .set_next_token(next_token)
            .send()
            .await?;
        let names = out
            .schemas()
            .iter()
            .filter_map(|s| s.schema_name().map(str::to_owned))
            .collect();
        Ok((names, out.next_token().map(str::to_owned)))
    }

    /// `ListSchemaVersions`: one page of versions and the next token.
    pub async fn list_schema_versions(
        &self,
        registry: &str,
        schema: &str,
        next_token: Option<String>,
    ) -> Result<(Vec<String>, Option<String>), SchemasError> {
        let out = self
            .client
            .list_schema_versions()
            .registry_name(registry)
            .schema_name(schema)
            .set_next_token(next_token)
            .send()
            .await?;
        let versions = out
            .schema_versions()
            .iter()
            .filter_map(|v| v.schema_version().map(str::to_owned))
            .collect();
        Ok((versions, out.next_token().map(str::to_owned)))
    }

    /// `DescribeSchema`: the schema's `Content` (empty when absent).
    pub async fn schema_content(
        &self,
        registry: &str,
        schema: &str,
    ) -> Result<String, SchemasError> {
        let out = self
            .client
            .describe_schema()
            .registry_name(registry)
            .schema_name(schema)
            .send()
            .await?;
        Ok(out.content().unwrap_or_default().to_owned())
    }

    /// `GetCodeBindingSource`: the code binding zip (empty when absent).
    pub async fn code_binding_source(
        &self,
        language: Option<&str>,
        registry: &str,
        schema: &str,
        version: &str,
    ) -> Result<Vec<u8>, SchemasError> {
        let out = self
            .client
            .get_code_binding_source()
            .set_language(language.map(str::to_owned))
            .registry_name(registry)
            .schema_name(schema)
            .schema_version(version)
            .send()
            .await?;
        Ok(out.body().map(|b| b.as_ref().to_vec()).unwrap_or_default())
    }

    /// `PutCodeBinding`: starts generating the code binding.
    pub async fn put_code_binding(
        &self,
        language: Option<&str>,
        registry: &str,
        schema: &str,
        version: &str,
    ) -> Result<(), SchemasError> {
        self.client
            .put_code_binding()
            .set_language(language.map(str::to_owned))
            .registry_name(registry)
            .schema_name(schema)
            .schema_version(version)
            .send()
            .await?;
        Ok(())
    }

    /// `DescribeCodeBinding`: the code binding's `Status`.
    pub async fn code_binding_status(
        &self,
        language: Option<&str>,
        registry: &str,
        schema: &str,
        version: &str,
    ) -> Result<Option<String>, SchemasError> {
        let out = self
            .client
            .describe_code_binding()
            .set_language(language.map(str::to_owned))
            .registry_name(registry)
            .schema_name(schema)
            .schema_version(version)
            .send()
            .await?;
        Ok(out.status().map(|s| s.as_str().to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// r24 F05: `Debug` of the session credentials prints none of them.
    #[test]
    fn session_credentials_debug_is_masked() {
        let c = SessionCredentials {
            region: Some("us-east-1".into()),
            access_key_id: "ASIAFAKEFAKEFAKE0000".into(),
            secret_access_key: "fake-secret-value".into(),
            session_token: Some("fake-token-value".into()),
        };
        assert_eq!(
            format!("{c:?}"),
            r#"SessionCredentials { region: Some("us-east-1"), access_key_id: "*****", secret_access_key: "*****", session_token: Some("*****") }"#
        );
    }
    use aws_smithy_mocks::{mock, mock_client};

    /// Review r10/w5 F8: only a credentials failure reads "Layers require credentials";
    /// a connection error keeps its cause.
    #[derive(Debug)]
    struct Wrap(Box<dyn std::error::Error + 'static>);
    impl std::fmt::Display for Wrap {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("dispatch failure")
        }
    }
    impl std::error::Error for Wrap {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&*self.0)
        }
    }

    #[test]
    fn layer_errors_tell_credentials_from_connection() {
        let creds = Wrap(Box::new(CredentialsError::not_loaded_no_source()));
        assert!(caused_by_credentials(&creds));
        let refused = Wrap(Box::new(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "Connection refused",
        )));
        assert!(!caused_by_credentials(&refused));
        assert_eq!(
            error_chain(&refused),
            "dispatch failure: Connection refused"
        );
    }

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

    /// A credentials chain that found nothing, like the default chain on a machine
    /// without credentials.
    #[derive(Debug)]
    struct NoCredentials;

    impl s3::config::ProvideCredentials for NoCredentials {
        fn provide_credentials<'a>(
            &'a self,
        ) -> aws_credential_types::provider::future::ProvideCredentials<'a>
        where
            Self: 'a,
        {
            aws_credential_types::provider::future::ProvideCredentials::ready(Err(
                CredentialsError::not_loaded("no provider found credentials"),
            ))
        }
    }

    /// A real SDK client whose endpoint is a closed local port (never AWS): requests
    /// fail in dispatch, before or at the connection.
    fn offline_s3(credentials: Option<s3::config::Credentials>) -> SdkS3 {
        let mut b = s3::Config::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .region(s3::config::Region::new("eu-west-1"))
            .endpoint_url("http://127.0.0.1:9");
        b = match credentials {
            Some(c) => b.credentials_provider(c),
            None => b.credentials_provider(NoCredentials),
        };
        SdkS3::new(s3::Client::from_conf(b.build()), "eu-west-1")
    }

    // F9: botocore's NoCredentialsError / EndpointConnectionError text, not
    // `An error occurred (Unknown) ...`.
    #[tokio::test]
    async fn non_service_errors_use_botocore_messages() {
        let e = offline_s3(None).head_object("b", "k").await.unwrap_err();
        assert_eq!(e, AwsError::Client("Unable to locate credentials".into()));
        // Expected text: botocore 1.x under `unshare -rn` (analysis/fix-r3-deploy.md).
        let creds = s3::config::Credentials::new("testing", "testing", None, None, "test");
        let api = offline_s3(Some(creds));
        let e = api
            .head_object("sam-rs-bucket", "k/x y+é.zip")
            .await
            .unwrap_err();
        let want = "Could not connect to the endpoint URL: \"https://sam-rs-bucket.s3.eu-west-1.amazonaws.com/k/x%20y%2B%C3%A9.zip\"";
        assert_eq!(e, AwsError::Client(want.into()));
        assert_eq!(crate::error::client_error("HeadObject", &e), want);
        let e = api
            .list_objects_v2("sam-rs-bucket", "p/")
            .await
            .unwrap_err();
        assert_eq!(
            e.to_string(),
            "Could not connect to the endpoint URL: \"https://sam-rs-bucket.s3.eu-west-1.amazonaws.com/?list-type=2&prefix=p%2F&encoding-type=url\""
        );
        let us = SdkS3::new(api.client.clone(), "us-east-1");
        assert_eq!(
            us.object_url("sam-rs-bucket", "k/x y+é.zip"),
            "https://sam-rs-bucket.s3.amazonaws.com/k/x%20y%2B%C3%A9.zip"
        );
        assert_eq!(
            service_url("cloudformation", Some("eu-west-1")),
            "https://cloudformation.eu-west-1.amazonaws.com/"
        );
        assert_eq!(
            service_url("api.ecr", None),
            "https://api.ecr.us-east-1.amazonaws.com/"
        );
    }

    // F9: only a service error (ClientError) means "absent"; a credentials failure
    // surfaces at HeadObject instead of being retried as a PutObject.
    #[tokio::test]
    async fn file_exists_propagates_non_service_errors() {
        let up = crate::uploaders::S3Uploader::new(
            std::sync::Arc::new(offline_s3(None)),
            Some("b".into()),
            None,
            sam_common::console::Console::capture([]),
        );
        let e = up.file_exists("k").await.unwrap_err();
        assert_eq!(e.to_string(), "Unable to locate credentials");

        let missing = mock!(s3::Client::head_object).then_error(|| {
            s3::operation::head_object::HeadObjectError::NotFound(
                s3::types::error::NotFound::builder().build(),
            )
        });
        let up = crate::uploaders::S3Uploader::new(
            std::sync::Arc::new(SdkS3::new(
                mock_client!(aws_sdk_s3, [&missing]),
                "us-east-1",
            )),
            Some("b".into()),
            None,
            sam_common::console::Console::capture([]),
        );
        assert!(!up.file_exists("k").await.unwrap());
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
