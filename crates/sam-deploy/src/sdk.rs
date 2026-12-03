//! aws-sdk-rust implementations of the `sam_common::aws::{s3, cloudformation, ecr}` traits
//! and of [`crate::uploaders::SignerApi`] (AWS Signer):
//! what the CLI wires in for real use. Each method maps the trait's request to one SDK
//! call and the response (or service error code/message) back. Nothing in sam-rs's tests
//! builds these against a real endpoint: the unit tests below use `aws-smithy-mocks`
//! clients, which answer in-process.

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
