//! `sam sync`'s code sync flows (`samcli/lib/sync/`): the factory that picks a flow per
//! resource (`sync_flow_factory.py`), the executor (`sync_flow_executor.py`) and its
//! exception handler, and the flows themselves ([`flows`]): Lambda Zip functions, Image
//! functions, layers (+ the function layer references they update), `AutoPublishAlias`
//! versions, REST / HTTP APIs and Step Functions state machines.
//!
//! Each flow runs `set_up`, `gather_resources`, `compare_local` / `compare_remote`, `sync`,
//! the sync-state hash update and `gather_dependencies` (`SyncFlow.execute`); dependencies
//! are queued behind it, deduplicated against the queue.
//!
//! shortcut: flows run one at a time in queue order (upstream submits them to a thread pool
//! guarded by per-resource locks); the per-flow API calls are the same, only concurrent
//! flows are serialized. Run them concurrently when large templates make it matter.

pub mod adl;
pub mod flows;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;

use sam_local::providers::{full_path, FunctionProvider, Stack};

use crate::sync::SyncState;

pub use flows::Flow;

/// Builds one resource (`ApplicationBuilder(..., is_building_specific_resource=True)`) and
/// returns its result. Dropping the future stops the build (an interrupted sync).
pub type BuildFn = Arc<
    dyn Fn(
            String,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<BuildResult, FlowError>> + Send>,
        > + Send
        + Sync,
>;

/// `ApplicationBuildResult`: what a build produced.
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize)]
pub struct BuildResult {
    /// `artifacts`: a Zip function's or a layer's folder, an Image function's image tag.
    #[serde(default)]
    pub artifacts: HashMap<String, String>,
    /// The build graph's first function definition
    /// (`build_graph.get_function_build_definitions()[0]`), `None` when it has none.
    #[serde(default)]
    pub first_function: Option<FunctionDefinition>,
}

/// The parts of a `FunctionBuildDefinition` the auto dependency layer reads.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct FunctionDefinition {
    pub dependencies_dir: String,
    pub download_dependencies: bool,
}

/// A flow's failure (`SyncFlowException.exception`).
#[derive(Debug, Clone, PartialEq)]
pub enum FlowError {
    /// `MissingPhysicalResourceError` (`None`: raised from a `ResourceNotFoundException`).
    MissingPhysical(Option<String>),
    /// `InfraSyncRequiredError(resource, reason)`.
    InfraSyncRequired(String, String),
    /// `NoLayerVersionsFoundError(layer arn)`.
    NoLayerVersions(String),
    /// `MissingFunctionBuildDefinition`.
    MissingBuildDefinition(String),
    /// `InvalidRuntimeDefinitionForFunction`.
    InvalidRuntime(String),
    /// `MissingLocalDefinition(resource, property)`.
    MissingLocalDefinition(String, String),
    /// Anything else: the message `sam` prints after `Error: ` (exit 1).
    Other(String),
    /// The build failed with this exit code (its output already printed).
    BuildExit(i32),
}

/// `str(exception)`: what a log line with `exc_info` shows after the exception class.
impl std::fmt::Display for FlowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FlowError::MissingPhysical(id) => write!(
                f,
                "{} is not found in remote.",
                id.as_deref().unwrap_or("None")
            ),
            FlowError::InfraSyncRequired(id, _) => write!(f, "{id} cannot be code synced."),
            FlowError::NoLayerVersions(arn) => {
                write!(f, "{arn} doesn't have any versions in remote.")
            }
            FlowError::MissingBuildDefinition(id) => {
                write!(f, "Build definition for {id} can't be found")
            }
            FlowError::InvalidRuntime(id) => write!(f, "Invalid Runtime definition for {id}"),
            FlowError::MissingLocalDefinition(id, prop) => {
                write!(f, "Resource {id} does not have {prop} specified.")
            }
            FlowError::Other(m) => f.write_str(m),
            // The build's own output already said why.
            FlowError::BuildExit(c) => write!(f, "Build failed (exit code {c})"),
        }
    }
}

/// `HELP_TEXT_FOR_SYNC_INFRA`.
pub const HELP_TEXT_FOR_SYNC_INFRA: &str = " Try sam sync without --code or sam deploy.";

/// The AWS clients and deploy settings the flows share (`DeployContext`).
pub struct Clients {
    pub lambda: aws_sdk_lambda::Client,
    pub apigateway: aws_sdk_apigateway::Client,
    pub apigatewayv2: aws_sdk_apigatewayv2::Client,
    pub sfn: aws_sdk_sfn::Client,
    /// Function zips of 50 MB and more go through S3.
    pub s3: crate::uploaders::S3Uploader,
    /// Image functions: ECR login and the Docker client that tags and pushes.
    pub ecr: Option<Arc<dyn sam_common::aws::ecr::EcrApi>>,
    pub docker: Option<Arc<dyn crate::uploaders::ImageClient>>,
}

/// Everything a flow reads (`BuildContext`, `DeployContext`, `SyncContext`, the stacks and
/// the physical id mapping).
pub struct Context {
    pub clients: Clients,
    pub stacks: Vec<Stack>,
    pub physical: HashMap<String, String>,
    pub stack_name: String,
    pub s3_bucket: Option<String>,
    pub image_repository: Option<String>,
    pub image_repositories: HashMap<String, String>,
    /// `--base-dir` (`BuildContext.use_base_dir`).
    pub base_dir: Option<PathBuf>,
    pub build: BuildFn,
    /// `use_built_resources`: the infra build's result (`application_build_result`).
    pub prebuilt: Option<BuildResult>,
    pub build_dir: PathBuf,
    pub state: SyncState,
}

impl Context {
    /// `SyncFlow.get_physical_id`.
    pub fn physical_id(&self, id: &str) -> Result<String, FlowError> {
        self.physical
            .get(id)
            .filter(|p| !p.is_empty())
            .cloned()
            .ok_or_else(|| FlowError::MissingPhysical(Some(id.to_owned())))
    }

    /// `get_resource_by_id`: the resource (Globals and intrinsics applied) at a full path.
    pub fn resource(&self, id: &str) -> Option<Value> {
        let (stack_path, logical) = match id.rsplit_once('/') {
            Some((s, l)) => (s, l),
            None => ("", id),
        };
        let stack = self.stacks.iter().find(|s| s.stack_path() == stack_path)?;
        let resources = stack.resources();
        if let Some(r) = resources.get(logical) {
            return Some(r.clone());
        }
        // `ResourceMetadataNormalizer.get_resource_id`: a `SamResourceId` names it too.
        resources
            .values()
            .find(|r| r["Metadata"]["SamResourceId"].as_str() == Some(logical))
            .cloned()
    }

    pub fn functions(&self) -> FunctionProvider {
        FunctionProvider::new(self.stacks.clone())
            .unwrap_or_else(|_| FunctionProvider::new(Vec::new()).expect("empty provider"))
    }

    /// The stack whose template holds `id`.
    fn stack_of(&self, id: &str) -> Option<&Stack> {
        let stack_path = id.rsplit_once('/').map_or("", |(s, _)| s);
        self.stacks.iter().find(|s| s.stack_path() == stack_path)
    }

    /// `get_definition_path`: a resource's local definition file (`DefinitionUri`,
    /// `BodyS3Location`, ...), against `--base-dir` or the resource's stack template dir.
    pub fn definition_path(&self, id: &str, resource: &Value) -> Option<PathBuf> {
        let field = match resource["Type"].as_str()? {
            "AWS::Serverless::Api"
            | "AWS::Serverless::HttpApi"
            | "AWS::Serverless::StateMachine" => "DefinitionUri",
            "AWS::ApiGateway::RestApi" | "AWS::ApiGatewayV2::Api" => "BodyS3Location",
            "AWS::StepFunctions::StateMachine" => "DefinitionS3Location",
            _ => {
                eprintln!("Couldn't find definition field name for resource {id}");
                return None;
            }
        };
        let file = resource["Properties"].get(field)?;
        let file = match file {
            Value::String(s) if !s.is_empty() => s.clone(),
            Value::Null => return None,
            // `Path.joinpath(dict)`: a TypeError upstream; nothing local to sync here.
            _ => return None,
        };
        match &self.base_dir {
            Some(b) => Some(b.join(&file)),
            None => {
                let stack = self.stack_of(id)?;
                let dir = Path::new(&stack.location)
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_default();
                Some(dir.join(file))
            }
        }
    }
}

/// `get_all_resource_ids`: every resource of every stack, in template order.
pub fn all_resource_ids(stacks: &[Stack]) -> Vec<String> {
    let mut out = Vec::new();
    for s in stacks {
        for (logical, r) in s.resources() {
            let id = r["Metadata"]["SamResourceId"]
                .as_str()
                .map_or(logical.clone(), str::to_owned);
            out.push(full_path(&s.stack_path(), &id));
        }
    }
    out
}

/// `get_unique_resource_ids`: the given ids, plus every resource of the given types.
pub fn unique_resource_ids(stacks: &[Stack], ids: &[String], types: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in ids {
        if !out.contains(id) {
            out.push(id.clone());
        }
    }
    if !types.is_empty() {
        for s in stacks {
            for (logical, r) in s.resources() {
                if r["Type"]
                    .as_str()
                    .is_some_and(|t| types.iter().any(|x| x == t))
                {
                    let id = full_path(&s.stack_path(), &logical);
                    if !out.contains(&id) {
                        out.push(id);
                    }
                }
            }
        }
    }
    out
}

/// How the executor reports a flow's failure (`default_exception_handler` for one-shot
/// syncs, the watch manager's own for `--watch`).
pub enum Handled {
    /// Logged; the other flows go on.
    Logged,
    /// Raised: the command fails with it.
    Raise(FlowError),
}

/// `default_exception_handler`.
pub fn default_exception_handler(e: FlowError) -> Handled {
    match e {
        FlowError::MissingPhysical(id) => {
            eprintln!(
                "Cannot find resource {} in remote.{HELP_TEXT_FOR_SYNC_INFRA}",
                id.as_deref().unwrap_or("None")
            );
        }
        FlowError::InfraSyncRequired(id, reason) => {
            eprintln!("Cannot code sync for {id} due to: {reason}.{HELP_TEXT_FOR_SYNC_INFRA}");
        }
        FlowError::NoLayerVersions(arn) => {
            eprintln!("Cannot find any versions for layer {arn}.{HELP_TEXT_FOR_SYNC_INFRA}");
        }
        FlowError::MissingBuildDefinition(id) => {
            eprintln!("Cannot find build definition for function {id}.{HELP_TEXT_FOR_SYNC_INFRA}");
        }
        FlowError::InvalidRuntime(id) => {
            eprintln!("No Runtime information found for function resource named {id}");
        }
        FlowError::MissingLocalDefinition(id, prop) => {
            eprintln!(
                "Resource {id} does not have {prop} specified. Skipping the sync.{HELP_TEXT_FOR_SYNC_INFRA}"
            );
        }
        other => return Handled::Raise(other),
    }
    Handled::Logged
}

/// `SyncFlowExecutor`: a queue of flows, run until it is empty.
#[derive(Default)]
pub struct Executor {
    queue: std::collections::VecDeque<Flow>,
}

impl Executor {
    /// `add_sync_flow(dedup=True)`.
    pub fn add(&mut self, flow: Flow) {
        if !self.queue.contains(&flow) {
            self.queue.push_back(flow);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Drops every queued flow (`ContinuousSyncFlowExecutor.stop`).
    pub fn clear(&mut self) {
        self.queue.clear();
    }

    /// `execute`: every queued flow and its dependencies; a flow error goes to `handler`,
    /// whose `Raise` stops the run with it.
    pub async fn execute(
        &mut self,
        ctx: &mut Context,
        handler: &mut dyn FnMut(FlowError) -> Handled,
    ) -> Result<(), FlowError> {
        while let Some(flow) = self.queue.pop_front() {
            let name = flow.log_name();
            eprintln!("\x1b[36mSyncing {name}...\x1b[0m");
            match flow.execute(ctx).await {
                Ok(deps) => {
                    for d in deps {
                        self.add(d);
                    }
                    let now = chrono::Local::now().format("%d/%b/%Y:%H:%M:%S");
                    eprintln!("\x1b[32m{now}: Finished syncing {name}.\x1b[0m");
                }
                Err(e) => {
                    if let Handled::Raise(e) = handler(e) {
                        return Err(e);
                    }
                }
            }
        }
        Ok(())
    }
}

/// `SyncFlowFactory.create_sync_flow`: the flow for a resource, `None` for a type that has
/// none (or a resource that is not there).
pub fn create_sync_flow(ctx: &Context, id: &str, dependency_layer: bool) -> Option<Flow> {
    let resource = ctx.resource(id)?;
    let ty = resource["Type"].as_str().unwrap_or("");
    match ty {
        "AWS::Lambda::Function" | "AWS::Serverless::Function" => {
            flows::lambda_flow(ctx, id, dependency_layer)
        }
        "AWS::Serverless::LayerVersion" | "AWS::Lambda::LayerVersion" => {
            flows::layer_flow(ctx, id, &resource)
        }
        "AWS::Serverless::Api" | "AWS::ApiGateway::RestApi" => {
            Some(Flow::RestApi { id: id.into() })
        }
        "AWS::Serverless::HttpApi" | "AWS::ApiGatewayV2::Api" => {
            Some(Flow::HttpApi { id: id.into() })
        }
        "AWS::Serverless::StateMachine" | "AWS::StepFunctions::StateMachine" => {
            Some(Flow::StepFunctions { id: id.into() })
        }
        _ => None,
    }
}

/// `execute_code_sync`: a flow per resource (warning for those without one), then the
/// executor with `default_exception_handler`.
pub async fn execute_code_sync(
    ctx: &mut Context,
    resource_ids: &[String],
    dependency_layer: bool,
) -> Result<(), FlowError> {
    let mut executor = Executor::default();
    for id in resource_ids {
        match create_sync_flow(ctx, id, dependency_layer) {
            Some(f) => executor.add(f),
            None => eprintln!("Cannot create SyncFlow for {id}. Skipping."),
        }
    }
    executor.execute(ctx, &mut default_exception_handler).await
}

/// `str(ClientError)` for an SDK error: `An error occurred (<Code>) when calling the <Op>
/// operation: <Message>`; a `ResourceNotFoundException` is the executor's
/// `MissingPhysicalResourceError()`. Every SDK crate re-exports the same `SdkError`.
pub(crate) fn sdk_error<E, R>(op: &str, e: aws_sdk_lambda::error::SdkError<E, R>) -> FlowError
where
    E: aws_sdk_lambda::error::ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
    R: std::fmt::Debug + Send + Sync + 'static,
{
    match crate::sdk::map_sdk_error(e, "") {
        sam_common::aws::AwsError::Service { code, .. } if code == "ResourceNotFoundException" => {
            FlowError::MissingPhysical(None)
        }
        sam_common::aws::AwsError::Service { code, message } => FlowError::Other(format!(
            "An error occurred ({code}) when calling the {op} operation: {message}"
        )),
        other => FlowError::Other(other.to_string()),
    }
}

impl Clients {
    /// The flows' SDK clients from the default chain (`--region`, `--profile`), with the
    /// deploy's S3 settings for large zips.
    pub async fn load(
        region: Option<String>,
        profile: Option<String>,
        s3: crate::uploaders::S3Uploader,
        ecr: Option<Arc<dyn sam_common::aws::ecr::EcrApi>>,
        docker: Option<Arc<dyn crate::uploaders::ImageClient>>,
    ) -> Self {
        let cfg = crate::sdk::load_config(region, profile).await;
        Clients {
            lambda: aws_sdk_lambda::Client::new(&cfg),
            apigateway: aws_sdk_apigateway::Client::new(&cfg),
            apigatewayv2: aws_sdk_apigatewayv2::Client::new(&cfg),
            sfn: aws_sdk_sfn::Client::new(&cfg),
            s3,
            ecr,
            docker,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_result_reads_what_sam_build_writes() {
        let r: BuildResult = serde_json::from_str(
            r#"{"artifacts":{"Fn":"/w/.aws-sam/build/Fn","Img":"img:v1"},
                "first_function":{"dependencies_dir":".aws-sam/deps/u","download_dependencies":false}}"#,
        )
        .unwrap();
        assert_eq!(r.artifacts["Img"], "img:v1");
        assert_eq!(
            r.first_function,
            Some(FunctionDefinition {
                dependencies_dir: ".aws-sam/deps/u".into(),
                download_dependencies: false
            })
        );
        let empty: BuildResult =
            serde_json::from_str(r#"{"artifacts":{},"first_function":null}"#).unwrap();
        assert_eq!(empty.first_function, None);
    }
}
