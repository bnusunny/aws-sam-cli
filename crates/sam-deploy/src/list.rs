//! Library side of `sam list` (upstream `samcli/lib/list`): the AWS reads the three
//! `sam list` producers make. The command (`sam-cli`) does the local template work and the
//! table / JSON output; this module only talks to CloudFormation, API Gateway (v1, v2) and
//! Cloud Control.

use aws_sdk_apigateway as apigw;
use aws_sdk_apigatewayv2 as apigwv2;
use aws_sdk_cloudcontrol as cloudcontrol;
use aws_sdk_cloudformation as cfn;
use aws_sdk_cloudformation::error::DisplayErrorContext;
use aws_sdk_cloudformation::error::{ProvideErrorMetadata, SdkError};

/// `AWS_LAMBDA_FUNCTION_URL`.
const LAMBDA_URL_TYPE: &str = "AWS::Lambda::Url";

/// A failed AWS read, in the producers' terms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListError {
    /// A CloudFormation `ValidationError` (`StackDoesNotExistInRegionError`).
    StackMissing,
    /// Any other client / transport error, as botocore's `str(ClientError)`
    /// (`SamListUnknownClientError` / `SamListUnknownBotoCoreError`).
    Client(String),
}

/// One `ListStackResources` summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackResource {
    pub logical_id: String,
    /// `None` while the resource has no physical id yet (`.get("PhysicalResourceId")`).
    pub physical_id: Option<String>,
    pub resource_type: String,
}

/// One `DescribeStacks` output (missing members are empty, as `.get(key, "")`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackOutput {
    pub key: String,
    pub value: String,
    pub description: String,
}

/// The clients `sam list` builds (`ListContext.init_clients` and the endpoint extras).
pub struct ListClients {
    cfn: cfn::Client,
    apigw: apigw::Client,
    apigwv2: apigwv2::Client,
    cloudcontrol: cloudcontrol::Client,
}

/// botocore's `str(ClientError)`: `An error occurred (<Code>) when calling the <Op>
/// operation: <Message>`; a transport error is its own text.
fn client_error<E, R>(op: &str, e: &SdkError<E, R>) -> String
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
    R: std::fmt::Debug,
{
    match e.as_service_error() {
        Some(se) => format!(
            "An error occurred ({}) when calling the {op} operation: {}",
            se.code().unwrap_or("Unknown"),
            se.message().unwrap_or("Unknown")
        ),
        None => DisplayErrorContext(e).to_string(),
    }
}

impl ListClients {
    /// Clients for `region` / `profile` from the default chain (`AWS_ENDPOINT_URL` honoured).
    pub async fn new(region: Option<String>, profile: Option<String>) -> Self {
        let cfg = crate::sdk::load_config(region, profile).await;
        ListClients {
            cfn: cfn::Client::new(&cfg),
            apigw: apigw::Client::new(&cfg),
            apigwv2: apigwv2::Client::new(&cfg),
            cloudcontrol: cloudcontrol::Client::new(&cfg),
        }
    }

    /// `ResourceMappingProducer.get_resources_info`: every page of `ListStackResources`.
    pub async fn stack_resources(&self, stack: &str) -> Result<Vec<StackResource>, ListError> {
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let resp = self
                .cfn
                .list_stack_resources()
                .stack_name(stack)
                .set_next_token(token.take())
                .send()
                .await
                .map_err(|e| {
                    if e.as_service_error().and_then(|s| s.code()) == Some("ValidationError") {
                        ListError::StackMissing
                    } else {
                        ListError::Client(client_error("ListStackResources", &e))
                    }
                })?;
            for s in resp.stack_resource_summaries() {
                out.push(StackResource {
                    logical_id: s.logical_resource_id().unwrap_or_default().to_owned(),
                    physical_id: s.physical_resource_id().map(str::to_owned),
                    resource_type: s.resource_type().unwrap_or_default().to_owned(),
                });
            }
            match resp.next_token() {
                Some(t) if !t.is_empty() => token = Some(t.to_owned()),
                _ => break,
            }
        }
        Ok(out)
    }

    /// `StackOutputsProducer.get_stack_info`: `Ok(None)` when the stack has no `Outputs`
    /// member (`NoOutputsForStackError`).
    pub async fn stack_outputs(&self, stack: &str) -> Result<Option<Vec<StackOutput>>, ListError> {
        let resp = self
            .cfn
            .describe_stacks()
            .stack_name(stack)
            .send()
            .await
            .map_err(|e| {
                if e.as_service_error().and_then(|s| s.code()) == Some("ValidationError") {
                    ListError::StackMissing
                } else {
                    ListError::Client(client_error("DescribeStacks", &e))
                }
            })?;
        let Some(s) = resp.stacks().first() else {
            return Err(ListError::StackMissing);
        };
        Ok(s.outputs.as_ref().map(|outs| {
            outs.iter()
                .map(|o| StackOutput {
                    key: o.output_key().unwrap_or_default().to_owned(),
                    value: o.output_value().unwrap_or_default().to_owned(),
                    description: o.description().unwrap_or_default().to_owned(),
                })
                .collect()
        }))
    }

    /// `EndpointsProducer.get_function_url`: the function URL Cloud Control reports for a
    /// function, `-` when there is none.
    pub async fn function_url(&self, identifier: &str) -> Result<String, ListError> {
        let resp = match self
            .cloudcontrol
            .get_resource()
            .type_name(LAMBDA_URL_TYPE)
            .identifier(identifier)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                if e.as_service_error().and_then(|s| s.code()) == Some("ResourceNotFoundException")
                {
                    return Ok("-".into());
                }
                return Err(ListError::Client(client_error("GetResource", &e)));
            }
        };
        let props = resp
            .resource_description()
            .and_then(|d| d.properties())
            .unwrap_or_default();
        if props.is_empty() {
            return Ok("-".into());
        }
        let v: serde_json::Value = serde_json::from_str(props)
            .map_err(|e| ListError::Client(format!("Expecting value: {e}")))?;
        Ok(match v.get("FunctionUrl") {
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => "-".into(),
        })
    }

    /// `EndpointsProducer.get_stage_list`: stage names of a REST (`v2 == false`) or HTTP /
    /// WebSocket API; an unknown API has none.
    pub async fn stages(&self, api_id: &str, v2: bool) -> Result<Vec<String>, ListError> {
        let not_found = |code: Option<&str>| code == Some("NotFoundException");
        if v2 {
            match self.apigwv2.get_stages().api_id(api_id).send().await {
                Ok(r) => Ok(r
                    .items()
                    .iter()
                    .filter_map(|s| s.stage_name().filter(|n| !n.is_empty()))
                    .map(str::to_owned)
                    .collect()),
                Err(e) if not_found(e.as_service_error().and_then(|s| s.code())) => Ok(vec![]),
                Err(e) => Err(ListError::Client(client_error("GetStages", &e))),
            }
        } else {
            match self.apigw.get_stages().rest_api_id(api_id).send().await {
                Ok(r) => Ok(r
                    .item()
                    .iter()
                    .filter_map(|s| s.stage_name().filter(|n| !n.is_empty()))
                    .map(str::to_owned)
                    .collect()),
                Err(e) if not_found(e.as_service_error().and_then(|s| s.code())) => Ok(vec![]),
                Err(e) => Err(ListError::Client(client_error("GetStages", &e))),
            }
        }
    }
}
