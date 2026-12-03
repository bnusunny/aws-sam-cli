//! The sync flows (`samcli/lib/sync/flows/*.py`).

use std::path::Path;

use base64::Engine;
use serde_json::Value;
use sha2::Digest;

use super::{sdk_error, Context, FlowError};
use crate::archive::{self, ZipPermissions};

/// `MAXIMUM_FUNCTION_ZIP_SIZE`: 50 MB, above which the zip goes through S3.
const MAXIMUM_FUNCTION_ZIP_SIZE: usize = 50 * 1024 * 1024;
/// `FUNCTION_SLEEP` / the `function_updated` waiter's delay, and its attempts.
const FUNCTION_SLEEP: std::time::Duration = std::time::Duration::from_secs(1);
const WAITER_MAX_ATTEMPTS: u32 = 60;

/// Where a Zip function's or a layer's zip comes from.
#[derive(Debug, Clone, PartialEq)]
pub enum ZipSource {
    /// Built by sam (`ZipFunctionSyncFlow` / `LayerSyncFlow`).
    Build,
    /// `SkipBuild` / a non-buildable local folder: zipped as is (`...SkipBuildDirectory`).
    Directory(String),
    /// A `.zip` code uri, sent as is (`...SkipBuildZipFile`).
    ZipFile(String),
}

/// One sync flow; equal flows are deduplicated in the queue (`_equality_keys`).
#[derive(Debug, Clone, PartialEq)]
pub enum Flow {
    /// `ZipFunctionSyncFlow` (and its SkipBuild variants; `adl`:
    /// `AutoDependencyLayerParentSyncFlow`).
    Zip {
        id: String,
        source: ZipSource,
        adl: bool,
    },
    /// `ImageFunctionSyncFlow`.
    Image { id: String },
    /// `AliasVersionSyncFlow`.
    Alias { id: String, alias: String },
    /// `LayerSyncFlow` (and its SkipBuild variants).
    Layer { id: String, source: ZipSource },
    /// `AutoDependencyLayerSyncFlow`: the dependencies layer of a function
    /// (`AwsSamAutoDependencyLayerNestedStack`).
    AdlLayer {
        function: String,
        dependencies_dir: String,
    },
    /// `FunctionLayerReferenceSync`.
    LayerRef {
        function: String,
        layer_arn: String,
        version: Option<i64>,
    },
    /// `RestApiSyncFlow`.
    RestApi { id: String },
    /// `HttpApiSyncFlow`.
    HttpApi { id: String },
    /// `StepFunctionsSyncFlow`.
    StepFunctions { id: String },
}

/// What `gather_resources` produced.
#[derive(Default)]
struct Gathered {
    zip: Option<Vec<u8>>,
    image: Option<String>,
    body: Option<String>,
    definition: Option<std::path::PathBuf>,
    local_sha: Option<String>,
    layer_arn: Option<String>,
    version: Option<i64>,
    /// The build's first function definition (`self._build_graph`).
    build_definition: Option<super::FunctionDefinition>,
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(sha2::Sha256::digest(data))
}

/// `base64.b64decode(remote).hex()`.
fn b64_hex(s: &str) -> String {
    base64::engine::general_purpose::STANDARD
        .decode(s)
        .map(hex::encode)
        .unwrap_or_default()
}

fn zip_folder(folder: &str) -> Result<Vec<u8>, FlowError> {
    archive::make_zip(folder, ZipPermissions::Lambda).map_err(|e| FlowError::Other(e.to_string()))
}

fn read_file(p: &str) -> Result<Vec<u8>, FlowError> {
    std::fs::read(p).map_err(|e| FlowError::Other(sam_common::error::py_oserror(e, p).to_string()))
}

/// `SyncFlowFactory._create_lambda_flow`.
pub(super) fn lambda_flow(ctx: &Context, id: &str, dependency_layer: bool) -> Option<Flow> {
    let provider = ctx.functions();
    let Some(f) = provider.get(id) else {
        eprintln!("Can't find function resource with '{id}' logical id");
        return None;
    };
    let skip_build = f
        .metadata
        .as_ref()
        .and_then(|m| m.get("SkipBuild"))
        .and_then(Value::as_bool)
        == Some(true);
    match f.packagetype.as_str() {
        "Zip" => {
            if f.inlinecode.is_some() {
                return None;
            }
            let codeuri = f.codeuri.clone().unwrap_or_default();
            if codeuri.ends_with(".zip") {
                return Some(Flow::Zip {
                    id: id.into(),
                    source: ZipSource::ZipFile(codeuri),
                    adl: false,
                });
            }
            if skip_build {
                return Some(Flow::Zip {
                    id: id.into(),
                    source: ZipSource::Directory(codeuri),
                    adl: false,
                });
            }
            let adl = dependency_layer && is_adl_runtime(f.runtime.as_deref());
            Some(Flow::Zip {
                id: id.into(),
                source: ZipSource::Build,
                adl,
            })
        }
        "Image" => {
            let buildable = !skip_build
                && f.metadata.as_ref().is_some_and(|m| {
                    m.get("Dockerfile").is_some_and(|v| v.as_str() != Some(""))
                        && m.get("DockerContext")
                            .is_some_and(|v| v.as_str() != Some(""))
                });
            if !buildable {
                eprintln!("Can't build image type function with '{id}' logical id");
                return None;
            }
            Some(Flow::Image { id: id.into() })
        }
        _ => None,
    }
}

/// `NestedStackManager.is_runtime_supported`.
pub fn is_adl_runtime(runtime: Option<&str>) -> bool {
    runtime.is_some_and(|r| {
        ["python", "nodejs", "java"]
            .iter()
            .any(|p| r.starts_with(p))
    })
}

/// `SyncFlowFactory._create_layer_flow`.
pub(super) fn layer_flow(ctx: &Context, id: &str, resource: &Value) -> Option<Flow> {
    let props = &resource["Properties"];
    let codeuri = match resource["Type"].as_str() {
        Some("AWS::Lambda::LayerVersion") => props.get("Content"),
        _ => props.get("ContentUri"),
    };
    let codeuri = match codeuri {
        Some(Value::String(s)) => Some(s.clone()),
        None => Some(".".to_owned()),
        _ => None,
    };
    let build_method = resource["Metadata"]["BuildMethod"].as_str();
    let skip_build = resource["Metadata"]["SkipBuild"].as_bool() == Some(true);
    let local = codeuri
        .as_deref()
        .filter(|c| !c.starts_with("s3://") && !c.starts_with("http"))
        .map(|c| {
            let dir = match &ctx.base_dir {
                Some(b) => b.clone(),
                None => ctx
                    .stack_of(id)
                    .and_then(|s| Path::new(&s.location).parent().map(Path::to_path_buf))
                    .unwrap_or_default(),
            };
            crate::paths::path_str(&dir.join(c))
        });
    // `BuildContext.is_layer_buildable`.
    let buildable = build_method.is_some()
        && !codeuri.as_deref().is_some_and(|c| c.ends_with(".zip"))
        && !skip_build;
    if buildable {
        return Some(Flow::Layer {
            id: id.into(),
            source: ZipSource::Build,
        });
    }
    match local {
        Some(p) if Path::new(&p).is_dir() => Some(Flow::Layer {
            id: id.into(),
            source: ZipSource::Directory(p),
        }),
        Some(p) if archive::is_zip_file(Path::new(&p)) => Some(Flow::Layer {
            id: id.into(),
            source: ZipSource::ZipFile(p),
        }),
        _ => {
            eprintln!("Can't create sync flow for '{id}' layer resource");
            None
        }
    }
}

impl Flow {
    /// `log_name`.
    pub fn log_name(&self) -> String {
        match self {
            Flow::Zip { id, .. } | Flow::Image { id } => format!("Lambda Function {id}"),
            Flow::Alias { id, alias } => format!("Alias {alias} and Version of {id}"),
            Flow::Layer { id, .. } => format!("Layer {id}"),
            Flow::AdlLayer { function, .. } => format!("Layer {}", adl_layer_logical_id(function)),
            Flow::LayerRef { function, .. } => format!("Function Layer Reference Sync {function}"),
            Flow::RestApi { id } => format!("RestApi {id}"),
            Flow::HttpApi { id } => format!("HttpApi {id}"),
            Flow::StepFunctions { id } => format!("StepFunctions {id}"),
        }
    }

    /// `sync_state_identifier`: class name `:` the flow's ids.
    fn state_id(&self) -> String {
        match self {
            Flow::Zip { id, source, adl } => {
                let class = match (source, adl) {
                    (ZipSource::ZipFile(_), _) => "ZipFunctionSyncFlowSkipBuildZipFile",
                    (ZipSource::Directory(_), _) => "ZipFunctionSyncFlowSkipBuildDirectory",
                    (ZipSource::Build, true) => "AutoDependencyLayerParentSyncFlow",
                    (ZipSource::Build, false) => "ZipFunctionSyncFlow",
                };
                format!("{class}:{id}")
            }
            Flow::Image { id } => format!("ImageFunctionSyncFlow:{id}"),
            Flow::Alias { id, alias } => format!("AliasVersionSyncFlow:{id}:{alias}"),
            Flow::Layer { id, source } => {
                let class = match source {
                    ZipSource::Build => "LayerSyncFlow",
                    ZipSource::Directory(_) => "LayerSyncFlowSkipBuildDirectory",
                    ZipSource::ZipFile(_) => "LayerSyncFlowSkipBuildZipFile",
                };
                format!("{class}:{id}")
            }
            Flow::AdlLayer { function, .. } => {
                format!(
                    "AutoDependencyLayerSyncFlow:{}",
                    adl_layer_logical_id(function)
                )
            }
            Flow::LayerRef {
                function,
                layer_arn,
                ..
            } => format!("FunctionLayerReferenceSync:{function}:{layer_arn}"),
            Flow::RestApi { id } => format!("RestApiSyncFlow:{id}"),
            Flow::HttpApi { id } => format!("HttpApiSyncFlow:{id}"),
            Flow::StepFunctions { id } => format!("StepFunctionsSyncFlow:{id}"),
        }
    }

    /// `SyncFlow.execute`.
    pub async fn execute(&self, ctx: &mut Context) -> Result<Vec<Flow>, FlowError> {
        let mut g = Gathered::default();
        self.set_up(ctx, &mut g).await?;
        self.gather(ctx, &mut g).await?;
        let stored = ctx.state.resource_hash(&self.state_id());
        let same_local = matches!((&g.local_sha, stored), (Some(l), Some(s)) if l == s);
        if same_local || self.compare_remote(ctx, &mut g).await? {
            eprintln!(
                "SyncFlow [{}]: Skipping resource update as the content didn't change",
                self.log_name()
            );
            return Ok(Vec::new());
        }
        self.sync(ctx, &mut g).await?;
        if let Some(sha) = &g.local_sha {
            ctx.state.update_resource_sync_state(&self.state_id(), sha);
        }
        self.dependencies(ctx, &g).await
    }

    async fn set_up(&self, ctx: &Context, g: &mut Gathered) -> Result<(), FlowError> {
        match self {
            Flow::RestApi { id } => {
                ctx.physical_id(id)?;
            }
            Flow::Layer { id, .. } => g.layer_arn = Some(layer_arn_from_physical(ctx, id)?),
            Flow::AdlLayer { function, .. } => {
                // `AutoDependencyLayerSyncFlow.set_up`: the layer by its generated name.
                let name = adl_layer_name(&ctx.stack_name, function);
                let out = ctx
                    .clients
                    .lambda
                    .list_layer_versions()
                    .layer_name(&name)
                    .send()
                    .await
                    .map_err(|e| sdk_error("ListLayerVersions", e))?;
                let Some(first) = out.layer_versions().first() else {
                    return Err(FlowError::NoLayerVersions(name));
                };
                let arn = first.layer_version_arn().unwrap_or_default();
                g.layer_arn = Some(arn.rsplit_once(':').map_or(arn, |(a, _)| a).to_owned());
            }
            _ => {}
        }
        Ok(())
    }

    async fn gather(&self, ctx: &Context, g: &mut Gathered) -> Result<(), FlowError> {
        match self {
            Flow::Zip { id, source, .. } | Flow::Layer { id, source } => {
                let zip = match source {
                    ZipSource::ZipFile(p) => read_file(p)?,
                    ZipSource::Directory(p) => zip_folder(p)?,
                    ZipSource::Build => {
                        let built = built(ctx, id).await?;
                        g.build_definition = built.first_function;
                        let folder = built.artifacts.get(id).cloned();
                        let folder = folder.ok_or_else(|| {
                            FlowError::Other(format!("No artifact was built for {id}"))
                        })?;
                        zip_folder(&folder)?
                    }
                };
                g.local_sha = Some(sha256_hex(&zip));
                g.zip = Some(zip);
            }
            Flow::AdlLayer {
                function,
                dependencies_dir,
            } => {
                let runtime = ctx
                    .functions()
                    .get(function)
                    .and_then(|f| f.runtime.clone())
                    .ok_or_else(|| FlowError::InvalidRuntime(function.clone()))?;
                let folder = update_layer_folder(
                    &ctx.build_dir,
                    dependencies_dir,
                    &adl_layer_logical_id(function),
                    function,
                    &runtime,
                )?;
                let zip = zip_folder(&folder)?;
                g.local_sha = Some(sha256_hex(&zip));
                g.zip = Some(zip);
            }
            Flow::Image { id } => {
                let image = built(ctx, id).await?.artifacts.get(id).cloned();
                if let (Some(img), Some(docker)) = (&image, &ctx.clients.docker) {
                    g.local_sha = docker.image_id(img).await.ok().filter(|i| !i.is_empty());
                }
                g.image = image;
            }
            Flow::LayerRef {
                layer_arn, version, ..
            } => {
                let v = match version {
                    Some(v) => *v,
                    None => latest_layer_version(ctx, layer_arn).await?,
                };
                g.version = Some(v);
                g.local_sha = Some(sha256_hex(v.to_string().as_bytes()));
            }
            Flow::RestApi { id } | Flow::HttpApi { id } => {
                let Some(r) = ctx.resource(id) else {
                    return Ok(());
                };
                g.definition = ctx.definition_path(id, &r);
                if let Some(p) = &g.definition {
                    let body = read_file(&crate::paths::path_str(p))?;
                    let body = String::from_utf8_lossy(&body).into_owned();
                    if !body.is_empty() {
                        g.local_sha = Some(sha256_hex(body.as_bytes()));
                        g.body = Some(body);
                    }
                }
            }
            Flow::StepFunctions { id } => {
                let Some(r) = ctx.resource(id) else {
                    return Ok(());
                };
                let subs = &r["Properties"]["DefinitionSubstitutions"];
                if !subs.is_null() && subs != &Value::Object(Default::default()) {
                    return Err(FlowError::InfraSyncRequired(
                        id.clone(),
                        "DefinitionSubstitutions field is specified.".into(),
                    ));
                }
                g.definition = ctx.definition_path(id, &r);
                if let Some(p) = &g.definition {
                    let body = read_file(&crate::paths::path_str(p))?;
                    let body = String::from_utf8_lossy(&body).into_owned();
                    if !body.is_empty() {
                        g.local_sha = Some(sha256_hex(body.as_bytes()));
                        g.body = Some(body);
                    }
                }
            }
            Flow::Alias { .. } => {}
        }
        Ok(())
    }

    /// `compare_remote`: true when the remote already has this content.
    async fn compare_remote(&self, ctx: &Context, g: &mut Gathered) -> Result<bool, FlowError> {
        match self {
            Flow::Zip { id, .. } => {
                let physical = ctx.physical_id(id)?;
                let out = ctx
                    .clients
                    .lambda
                    .get_function()
                    .function_name(&physical)
                    .send()
                    .await
                    .map_err(|e| sdk_error("GetFunction", e))?;
                let remote = out
                    .configuration()
                    .and_then(|c| c.code_sha256())
                    .map(b64_hex)
                    .unwrap_or_default();
                Ok(g.local_sha.as_deref() == Some(remote.as_str()))
            }
            Flow::Layer { .. } | Flow::AdlLayer { .. } => {
                let arn = g.layer_arn.clone().unwrap_or_default();
                let old = latest_layer_version(ctx, &arn).await?;
                g.version = Some(old);
                let out = ctx
                    .clients
                    .lambda
                    .get_layer_version()
                    .layer_name(&arn)
                    .version_number(old)
                    .send()
                    .await
                    .map_err(|e| sdk_error("GetLayerVersion", e))?;
                let remote = out
                    .content()
                    .and_then(|c| c.code_sha256())
                    .map(b64_hex)
                    .unwrap_or_default();
                Ok(g.local_sha.as_deref() == Some(remote.as_str()))
            }
            _ => Ok(false),
        }
    }

    async fn sync(&self, ctx: &mut Context, g: &mut Gathered) -> Result<(), FlowError> {
        let lambda = ctx.clients.lambda.clone();
        match self {
            Flow::Zip { id, .. } => {
                let Some(zip) = g.zip.take() else {
                    return Ok(());
                };
                let physical = ctx.physical_id(id)?;
                if zip.len() < MAXIMUM_FUNCTION_ZIP_SIZE {
                    lambda
                        .update_function_code()
                        .function_name(&physical)
                        .zip_file(aws_sdk_lambda::primitives::Blob::new(zip))
                        .send()
                        .await
                        .map_err(|e| sdk_error("UpdateFunctionCode", e))?;
                } else {
                    let md5 = archive::md5_hex(&zip);
                    let key = crate::uploaders::object_name(&md5, None);
                    let url = ctx
                        .clients
                        .s3
                        .upload_bytes(zip, &key)
                        .await
                        .map_err(|e| FlowError::Other(e.to_string()))?;
                    let key = url
                        .get(5..)
                        .and_then(|u| u.split_once('/'))
                        .map_or(key.clone(), |(_, k)| k.to_owned());
                    lambda
                        .update_function_code()
                        .function_name(&physical)
                        .set_s3_bucket(ctx.s3_bucket.clone())
                        .s3_key(key)
                        .send()
                        .await
                        .map_err(|e| sdk_error("UpdateFunctionCode", e))?;
                }
                wait_for_function_update(ctx, &physical, None).await?;
                self.publish_latest_published(ctx, id, &physical).await?;
            }
            Flow::Image { id } => {
                let Some(image) = g.image.clone() else {
                    return Ok(());
                };
                let physical = ctx.physical_id(id)?;
                let mut repo = ctx
                    .image_repository
                    .clone()
                    .or_else(|| ctx.image_repositories.get(id).cloned());
                if repo.is_none() {
                    let out = lambda
                        .get_function()
                        .function_name(&physical)
                        .send()
                        .await
                        .map_err(|e| sdk_error("GetFunction", e))?;
                    let uri = out.code().and_then(|c| c.image_uri()).unwrap_or_default();
                    repo = Some(uri.split(':').next().unwrap_or_default().to_owned());
                }
                let uploader = crate::uploaders::EcrUploader::new(
                    ctx.clients.ecr.clone(),
                    ctx.clients.docker.clone(),
                    repo,
                    Default::default(),
                    sam_common::console::Console::live(),
                );
                let uri = uploader
                    .upload(&image, id)
                    .await
                    .map_err(|e| FlowError::Other(e.to_string()))?;
                lambda
                    .update_function_code()
                    .function_name(&physical)
                    .image_uri(uri)
                    .send()
                    .await
                    .map_err(|e| sdk_error("UpdateFunctionCode", e))?;
                wait_for_function_update(ctx, &physical, None).await?;
                self.publish_latest_published(ctx, id, &physical).await?;
            }
            Flow::Alias { id, alias } => {
                let physical = ctx.physical_id(id)?;
                let out = lambda
                    .publish_version()
                    .function_name(&physical)
                    .send()
                    .await
                    .map_err(|e| sdk_error("PublishVersion", e))?;
                let version = out.version().map(str::to_owned);
                g.local_sha = Some(sha256_hex(version.as_deref().unwrap_or("None").as_bytes()));
                if let Some(v) = version {
                    lambda
                        .update_alias()
                        .function_name(&physical)
                        .name(alias)
                        .function_version(v)
                        .send()
                        .await
                        .map_err(|e| sdk_error("UpdateAlias", e))?;
                }
            }
            Flow::Layer { id, .. } | Flow::AdlLayer { function: id, .. } => {
                let arn = g.layer_arn.clone().unwrap_or_default();
                let runtimes = match self {
                    Flow::AdlLayer { function, .. } => vec![ctx
                        .functions()
                        .get(function)
                        .and_then(|f| f.runtime.clone())
                        .ok_or_else(|| FlowError::InvalidRuntime(function.clone()))?],
                    _ => ctx
                        .resource(id)
                        .and_then(|r| r["Properties"]["CompatibleRuntimes"].as_array().cloned())
                        .unwrap_or_default()
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect(),
                };
                let zip = g.zip.take().unwrap_or_default();
                let out = lambda
                    .publish_layer_version()
                    .layer_name(&arn)
                    .content(
                        aws_sdk_lambda::types::LayerVersionContentInput::builder()
                            .zip_file(aws_sdk_lambda::primitives::Blob::new(zip))
                            .build(),
                    )
                    .set_compatible_runtimes(Some(
                        runtimes.iter().map(|r| r.as_str().into()).collect(),
                    ))
                    .send()
                    .await
                    .map_err(|e| sdk_error("PublishLayerVersion", e))?;
                let old = g.version;
                g.version = Some(out.version());
                if let Some(old) = old {
                    lambda
                        .delete_layer_version()
                        .layer_name(&arn)
                        .version_number(old)
                        .send()
                        .await
                        .map_err(|e| sdk_error("DeleteLayerVersion", e))?;
                }
            }
            Flow::LayerRef {
                function,
                layer_arn,
                ..
            } => {
                let v = g.version.unwrap_or_default();
                let new_arn = format!("{layer_arn}:{v}");
                let physical = ctx.physical_id(function)?;
                let out = lambda
                    .get_function()
                    .function_name(&physical)
                    .send()
                    .await
                    .map_err(|e| sdk_error("GetFunction", e))?;
                let mut arns: Vec<String> = out
                    .configuration()
                    .map(|c| c.layers())
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|l| l.arn().map(str::to_owned))
                    .collect();
                let prefix = format!("SyncFlow [{}]: ", self.log_name());
                if arns.contains(&new_arn) {
                    eprintln!("{prefix}Lambda Function ({function}) is already up to date with new Layer version ({v}).");
                    return Ok(());
                }
                let old: Vec<&String> = arns
                    .iter()
                    .filter(|a| a.starts_with(layer_arn.as_str()))
                    .collect();
                let Some(old) = (old.len() == 1).then(|| old[0].clone()) else {
                    eprintln!(
                        "{prefix}Lambda Function ({function}) does not have layer ({layer_arn}).{}",
                        super::HELP_TEXT_FOR_SYNC_INFRA
                    );
                    return Ok(());
                };
                arns.retain(|a| a != &old);
                arns.push(new_arn);
                lambda
                    .update_function_configuration()
                    .function_name(&physical)
                    .set_layers(Some(arns))
                    .send()
                    .await
                    .map_err(|e| sdk_error("UpdateFunctionConfiguration", e))?;
                wait_for_function_update(ctx, &physical, None).await?;
            }
            Flow::RestApi { id } => {
                let physical = ctx.physical_id(id)?;
                if g.definition.is_none() {
                    return Err(FlowError::MissingLocalDefinition(
                        id.clone(),
                        "DefinitionUri".into(),
                    ));
                }
                rest_api_sync(ctx, id, &physical, g.body.clone().unwrap_or_default()).await?;
            }
            Flow::HttpApi { id } => {
                let physical = ctx.physical_id(id)?;
                if g.definition.is_none() {
                    return Err(FlowError::MissingLocalDefinition(
                        id.clone(),
                        "DefinitionUri".into(),
                    ));
                }
                if let Some(body) = &g.body {
                    ctx.clients
                        .apigatewayv2
                        .reimport_api()
                        .api_id(&physical)
                        .body(body)
                        .send()
                        .await
                        .map_err(|e| sdk_error("ReimportApi", e))?;
                }
            }
            Flow::StepFunctions { id } => {
                let physical = ctx.physical_id(id)?;
                if g.definition.is_none() {
                    return Err(FlowError::MissingLocalDefinition(
                        id.clone(),
                        "DefinitionUri".into(),
                    ));
                }
                ctx.clients
                    .sfn
                    .update_state_machine()
                    .state_machine_arn(&physical)
                    .set_definition(g.body.clone())
                    .send()
                    .await
                    .map_err(|e| sdk_error("UpdateStateMachine", e))?;
            }
        }
        Ok(())
    }

    /// `auto_publish_latest_invocable`: `PublishToLatestPublished` with a capacity
    /// provider publishes a version after the code update.
    async fn publish_latest_published(
        &self,
        ctx: &Context,
        id: &str,
        physical: &str,
    ) -> Result<(), FlowError> {
        let Some(r) = ctx.resource(id) else {
            return Ok(());
        };
        let p = &r["Properties"];
        let publish = p["PublishToLatestPublished"].as_bool() == Some(true)
            || p["PublishToLatestPublished"].as_str() == Some("true");
        if !publish || p["CapacityProviderConfig"].is_null() {
            return Ok(());
        }
        let out = ctx
            .clients
            .lambda
            .publish_version()
            .function_name(physical)
            .publish_to(aws_sdk_lambda::types::FunctionVersionLatestPublished::LatestPublished)
            .send()
            .await
            .map_err(|e| sdk_error("PublishVersion", e))?;
        let v = out.version().unwrap_or_default().to_owned();
        wait_for_function_update(ctx, physical, Some(&v)).await
    }

    /// `gather_dependencies`.
    async fn dependencies(&self, ctx: &Context, g: &Gathered) -> Result<Vec<Flow>, FlowError> {
        match self {
            Flow::Zip { id, .. } | Flow::Image { id } => {
                let adl = matches!(self, Flow::Zip { adl: true, .. });
                let physical = ctx.physical_id(id)?;
                function_updated_waiter(ctx, &physical).await?;
                let Some(r) = ctx.resource(id) else {
                    return Err(FlowError::Other(format!("Unable to find function {id}")));
                };
                let mut out = Vec::new();
                if let Some(alias) = r["Properties"]["AutoPublishAlias"].as_str() {
                    out.push(Flow::Alias {
                        id: id.clone(),
                        alias: alias.to_owned(),
                    });
                }
                if adl {
                    // `AutoDependencyLayerParentSyncFlow.gather_dependencies`: the layer is
                    // queued only when the build downloaded the dependencies again.
                    let Some(d) = &g.build_definition else {
                        return Err(FlowError::MissingBuildDefinition(id.clone()));
                    };
                    if d.download_dependencies {
                        out.push(Flow::AdlLayer {
                            function: id.clone(),
                            dependencies_dir: d.dependencies_dir.clone(),
                        });
                    }
                }
                Ok(out)
            }
            Flow::Layer { id, .. } => {
                let arn = g.layer_arn.clone().unwrap_or_default();
                Ok(ctx
                    .functions()
                    .get_all()
                    .iter()
                    .filter(|f| {
                        f.layers
                            .iter()
                            .any(|l| sam_providers::full_path(&l.stack_path, &l.arn) == *id)
                    })
                    .map(|f| Flow::LayerRef {
                        function: f.full_path(),
                        layer_arn: arn.clone(),
                        version: g.version,
                    })
                    .collect())
            }
            Flow::AdlLayer { function, .. } => Ok(vec![Flow::LayerRef {
                function: function.clone(),
                layer_arn: g.layer_arn.clone().unwrap_or_default(),
                version: g.version,
            }]),
            _ => Ok(Vec::new()),
        }
    }
}

/// `_use_prebuilt_resources` (the infra build's result) or `_build_resources_from_scratch`.
async fn built(ctx: &Context, id: &str) -> Result<super::BuildResult, FlowError> {
    match &ctx.prebuilt {
        Some(r) => Ok(r.clone()),
        None => (ctx.build)(id.to_owned()).await,
    }
}

/// `LayerSyncFlow.set_up`: the layer ARN from its version's physical id (or, for a layer
/// CloudFormation renamed, the `<id><10 chars>` resource that is not in the template).
fn layer_arn_from_physical(ctx: &Context, id: &str) -> Result<String, FlowError> {
    let strip = |p: &str| p.rsplit_once(':').map_or(p, |(a, _)| a).to_owned();
    if let Some(p) = ctx.physical.get(id) {
        return Ok(strip(p));
    }
    let re = regex::Regex::new(&format!("^{}[0-9a-z]{{10}}$", regex::escape(id)))
        .map_err(|e| FlowError::Other(e.to_string()))?;
    let mut ids: Vec<&String> = ctx.physical.keys().collect();
    ids.sort();
    for logical in ids {
        if ctx.resource(logical).is_some() || !re.is_match(logical) {
            continue;
        }
        return Ok(strip(&ctx.physical_id(logical)?));
    }
    Err(FlowError::MissingPhysical(Some(id.to_owned())))
}

/// `get_latest_layer_version`.
async fn latest_layer_version(ctx: &Context, arn: &str) -> Result<i64, FlowError> {
    let out = ctx
        .clients
        .lambda
        .list_layer_versions()
        .layer_name(arn)
        .send()
        .await
        .map_err(|e| sdk_error("ListLayerVersions", e))?;
    out.layer_versions()
        .first()
        .map(|v| v.version())
        .ok_or_else(|| FlowError::NoLayerVersions(arn.to_owned()))
}

/// `wait_for_function_update_complete`: `GetFunction` until the update is no longer
/// `InProgress`.
async fn wait_for_function_update(
    ctx: &Context,
    physical: &str,
    qualifier: Option<&str>,
) -> Result<(), FlowError> {
    loop {
        let out = ctx
            .clients
            .lambda
            .get_function()
            .function_name(physical)
            .set_qualifier(qualifier.map(str::to_owned))
            .send()
            .await
            .map_err(|e| sdk_error("GetFunction", e))?;
        let status = out
            .configuration()
            .and_then(|c| c.last_update_status())
            .map(|s| s.as_str().to_owned())
            .unwrap_or_default();
        if status != "InProgress" {
            return Ok(());
        }
        tokio::time::sleep(FUNCTION_SLEEP).await;
    }
}

/// The `function_updated` waiter (`Delay: 1, MaxAttempts: 60`): `GetFunctionConfiguration`
/// until `LastUpdateStatus` is `Successful`.
async fn function_updated_waiter(ctx: &Context, physical: &str) -> Result<(), FlowError> {
    for attempt in 1..=WAITER_MAX_ATTEMPTS {
        let out = ctx
            .clients
            .lambda
            .get_function_configuration()
            .function_name(physical)
            .send()
            .await
            .map_err(|e| sdk_error("GetFunctionConfiguration", e))?;
        match out.last_update_status().map(|s| s.as_str()) {
            Some("Successful") => return Ok(()),
            Some("Failed") => {
                return Err(FlowError::Other(
                    "Waiter FunctionUpdated failed: Waiter encountered a terminal failure state: For expression \"LastUpdateStatus\" we matched expected path: \"Failed\"".into(),
                ))
            }
            _ if attempt == WAITER_MAX_ATTEMPTS => {
                return Err(FlowError::Other(
                    "Waiter FunctionUpdated failed: Max attempts exceeded".into(),
                ))
            }
            _ => tokio::time::sleep(FUNCTION_SLEEP).await,
        }
    }
    Ok(())
}

/// `RestApiSyncFlow.sync`: put the definition, deploy it, point the stages at the new
/// deployment and delete the deployments they had.
async fn rest_api_sync(
    ctx: &Context,
    id: &str,
    physical: &str,
    body: String,
) -> Result<(), FlowError> {
    let api = &ctx.clients.apigateway;
    api.put_rest_api()
        .rest_api_id(physical)
        .mode(aws_sdk_apigateway::types::PutMode::Overwrite)
        .body(aws_sdk_apigateway::primitives::Blob::new(body))
        .send()
        .await
        .map_err(|e| sdk_error("PutRestApi", e))?;
    let dep = api
        .create_deployment()
        .rest_api_id(physical)
        .description("Created by SAM Sync")
        .send()
        .await
        .map_err(|e| sdk_error("CreateDeployment", e))?;
    let new_dep = dep.id().map(str::to_owned);

    // `_collect_stages`.
    let mut stages: Vec<String> = Vec::new();
    if let Some(r) = ctx.resource(id) {
        if r["Type"] == "AWS::Serverless::Api" {
            let stage_name = r["Properties"]["StageName"].as_str().map(str::to_owned);
            if let Some(s) = &stage_name {
                stages.push(s.clone());
            }
            if stage_name.as_deref() != Some("Stage") {
                let out = api
                    .get_stages()
                    .rest_api_id(physical)
                    .send()
                    .await
                    .map_err(|e| sdk_error("GetStages", e))?;
                if out.item().iter().any(|s| s.stage_name() == Some("Stage"))
                    && !stages.iter().any(|s| s == "Stage")
                {
                    stages.push("Stage".into());
                }
            }
        }
    }
    let ids = super::all_resource_ids(&ctx.stacks);
    let of_type = |t: &str| -> Vec<(String, Value)> {
        ids.iter()
            .filter_map(|i| ctx.resource(i).map(|r| (i.clone(), r)))
            .filter(|(_, r)| r["Type"] == t)
            .collect()
    };
    let deployments = of_type("AWS::ApiGateway::Deployment");
    for (_, stage) in of_type("AWS::ApiGateway::Stage") {
        let p = &stage["Properties"];
        if p["DeploymentId"].is_null() {
            continue;
        }
        let matches = deployments.iter().any(|(dep_id, _)| {
            p["DeploymentId"] == Value::String(dep_id.rsplit('/').next().unwrap_or("").into())
                && p["RestApiId"] == Value::String(id.into())
        });
        if matches {
            if let Some(s) = p["StageName"].as_str() {
                if !stages.iter().any(|x| x == s) {
                    stages.push(s.to_owned());
                }
            }
        }
    }

    // `_update_stages`.
    let mut prev: Vec<String> = Vec::new();
    for stage in &stages {
        let out = api
            .get_stage()
            .rest_api_id(physical)
            .stage_name(stage)
            .send()
            .await
            .map_err(|e| sdk_error("GetStage", e))?;
        if let Some(d) = out.deployment_id() {
            if !prev.iter().any(|p| p == d) {
                prev.push(d.to_owned());
            }
        }
        api.update_stage()
            .rest_api_id(physical)
            .stage_name(stage)
            .patch_operations(
                aws_sdk_apigateway::types::PatchOperation::builder()
                    .op(aws_sdk_apigateway::types::Op::Replace)
                    .path("/deploymentId")
                    .set_value(new_dep.clone())
                    .build(),
            )
            .send()
            .await
            .map_err(|e| sdk_error("UpdateStage", e))?;
        api.flush_stage_cache()
            .rest_api_id(physical)
            .stage_name(stage)
            .send()
            .await
            .map_err(|e| sdk_error("FlushStageCache", e))?;
        api.flush_stage_authorizers_cache()
            .rest_api_id(physical)
            .stage_name(stage)
            .send()
            .await
            .map_err(|e| sdk_error("FlushStageAuthorizersCache", e))?;
    }
    // `_delete_deployments`: a failure is a warning.
    for d in prev {
        if api
            .delete_deployment()
            .rest_api_id(physical)
            .deployment_id(&d)
            .send()
            .await
            .is_err()
        {
            eprintln!(
                "\x1b[33mDelete deployment for {d} failed, it may be due to the it being used by another stage. please check the console to see if you have other stages that needs to be updated.\x1b[0m"
            );
        }
    }
    Ok(())
}

/// `NestedStackBuilder.get_layer_logical_id`.
pub fn adl_layer_logical_id(function: &str) -> String {
    let hash = archive::md5_hex(function.as_bytes());
    let clean: String = function
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    format!("{}{}DepLayer", truncate(&clean, 48), &hash[..8])
}

/// `NestedStackBuilder.get_layer_name`.
pub fn adl_layer_name(stack_name: &str, function: &str) -> String {
    let hash = archive::md5_hex(function.as_bytes());
    let clean: String = function
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    let stack_hash = archive::md5_hex(stack_name.as_bytes());
    format!(
        "{}{}-{}{}-DepLayer",
        truncate(stack_name, 16),
        &stack_hash[..8],
        truncate(&clean, 22),
        &hash[..8]
    )
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// `get_layer_subfolder`.
pub fn layer_subfolder(runtime: &str) -> &'static str {
    if runtime.starts_with("python") {
        "python"
    } else if runtime.starts_with("nodejs") {
        "nodejs"
    } else if runtime.starts_with("java") {
        "java"
    } else if runtime.starts_with("ruby") {
        "ruby/lib"
    } else {
        ""
    }
}

/// `NestedStackManager.update_layer_folder`: `<build dir>/<layer id>/<subfolder>` holding a
/// copy of the dependencies, plus `AWS_SAM_CLI_README`; returns the layer root.
pub fn update_layer_folder(
    build_dir: &Path,
    dependencies_dir: &str,
    layer_logical_id: &str,
    function: &str,
    runtime: &str,
) -> Result<String, FlowError> {
    let io = |e: std::io::Error| FlowError::Other(e.to_string());
    let root = build_dir.join(layer_logical_id);
    if root.exists() {
        std::fs::remove_dir_all(&root).map_err(io)?;
    }
    std::fs::create_dir_all(&root).map_err(io)?;
    if Path::new(dependencies_dir).is_dir() {
        let contents = root.join(layer_subfolder(runtime));
        std::fs::create_dir_all(&contents).map_err(io)?;
        copy_tree(Path::new(dependencies_dir), &contents).map_err(io)?;
    }
    std::fs::write(
        root.join("AWS_SAM_CLI_README"),
        format!("This layer contains dependencies of function {function} and automatically added by AWS SAM CLI command 'sam sync'"),
    )
    .map_err(io)?;
    Ok(crate::paths::path_str(&root))
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let dst = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            std::fs::create_dir_all(&dst)?;
            copy_tree(&e.path(), &dst)?;
        } else {
            std::fs::copy(e.path(), dst)?;
        }
    }
    Ok(())
}
