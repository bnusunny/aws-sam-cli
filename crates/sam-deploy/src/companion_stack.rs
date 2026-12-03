//! The ECR companion stack behind `--resolve-image-repos`
//! (`samcli/lib/bootstrap/companion_stack/{data_types,companion_stack_builder,
//! companion_stack_manager}.py`, `samcli/lib/bootstrap/stack_builder.py`).
//!
//! Entry point: [`sync_ecr_stack`]. It creates, updates or deletes the stack
//! `<stack>-<md5[:8]>-CompanionStack` holding one `AWS::ECR::Repository` per Image function
//! that has no repository yet, and returns `image_repositories` with the companion repo URIs
//! added. `sam deploy` calls it after `--resolve-s3` and before packaging; the `--guided`
//! flow (`GuidedContext.prompt_image_repository` / `sync_ecr_stack` in
//! `guided_context.py`) should reuse the same function and the [`CompanionStackManager`]
//! (`set_functions`, `get_repository_mapping`, `get_unreferenced_repos`,
//! `delete_unreferenced_repos`, `sync_repos`, `is_repo_uri`) rather than re-deriving names.
//!
//! The CloudFormation calls the managed-stack trait does not have (`CreateStack`,
//! `UpdateStack`, `ListStackResources`) are in [`CompanionStackApi`], and the account ID
//! (upstream: `sts.get_caller_identity()`) comes through [`AccountIdSource`]; both are kept
//! out of `sam_common::aws::cloudformation::CloudFormationApi` on purpose.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use sam_common::aws::cloudformation::{CloudFormationApi, DeleteStackInput};
use sam_common::aws::ecr::EcrApi;
use sam_common::aws::s3::{BoxFuture, S3Api};
use sam_common::aws::AwsError;

use crate::archive::md5_hex;
use crate::bootstrap::SAM_CLI_VERSION;
use crate::deployer::{wait, Waiter};
use crate::error::{client_error, error_code, DeployError, Result};
use crate::uploaders::{object_name, S3Uploader};
use sam_common::console::Console;

/// One `ListStackResources` summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackResourceSummary {
    pub logical_resource_id: String,
    pub physical_resource_id: String,
    pub resource_type: String,
}

/// The CloudFormation calls the companion stack needs beyond `CloudFormationApi`.
pub trait CompanionStackApi: Send + Sync {
    fn create_stack<'a>(
        &'a self,
        stack_name: &'a str,
        template_url: &'a str,
        capabilities: &'a [String],
    ) -> BoxFuture<'a, std::result::Result<(), AwsError>>;
    fn update_stack<'a>(
        &'a self,
        stack_name: &'a str,
        template_url: &'a str,
        capabilities: &'a [String],
    ) -> BoxFuture<'a, std::result::Result<(), AwsError>>;
    fn list_stack_resources<'a>(
        &'a self,
        stack_name: &'a str,
    ) -> BoxFuture<'a, std::result::Result<Vec<StackResourceSummary>, AwsError>>;
}

/// `boto3.client("sts").get_caller_identity()["Account"]`.
pub trait AccountIdSource: Send + Sync {
    fn account_id(&self) -> BoxFuture<'_, std::result::Result<String, AwsError>>;
}

/// A fixed account ID (tests).
pub struct StaticAccountId(pub String);

impl AccountIdSource for StaticAccountId {
    fn account_id(&self) -> BoxFuture<'_, std::result::Result<String, AwsError>> {
        Box::pin(async move { Ok(self.0.clone()) })
    }
}

/// The clients `sync_ecr_stack` uses.
#[derive(Clone)]
pub struct CompanionClients {
    pub cloudformation: Arc<dyn CloudFormationApi>,
    pub stacks: Arc<dyn CompanionStackApi>,
    pub ecr: Arc<dyn EcrApi>,
    pub s3: Arc<dyn S3Api>,
    pub account: Arc<dyn AccountIdSource>,
}

/// A botocore error that escapes `sync_ecr_stack` uncaught: `command_exception_handler`
/// turns a `ClientError` into `AWSServiceClientError(str(ex) + <config docs hint>)`; other
/// botocore errors become `SDKError(str(ex))`.
fn raw_client_error(operation: &str, e: &AwsError) -> DeployError {
    match e {
        AwsError::Service { .. } => DeployError::Aws(format!(
            "{}\n\nFor more information please visit: https://docs.aws.amazon.com/cli/latest/userguide/cli-configure-files.html",
            client_error(operation, e)
        )),
        other => DeployError::Aws(other.to_string()),
    }
}

/// `str_checksum`: md5 hex of the UTF-8 bytes.
fn str_checksum(s: &str) -> String {
    md5_hex(s.as_bytes())
}

fn escape(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        .collect()
}

/// `CompanionStack`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanionStack {
    pub parent_stack_name: String,
    pub escaped_parent_stack_name: String,
    pub parent_stack_hash: String,
    pub stack_name: String,
}

impl CompanionStack {
    pub fn new(parent_stack_name: &str) -> Self {
        let hash = str_checksum(parent_stack_name);
        let head: String = parent_stack_name.chars().take(104).collect();
        CompanionStack {
            parent_stack_name: parent_stack_name.into(),
            escaped_parent_stack_name: escape(parent_stack_name),
            stack_name: format!("{head}-{}-CompanionStack", &hash[..8]),
            parent_stack_hash: hash,
        }
    }
}

/// `ECRRepo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EcrRepo {
    pub logical_id: String,
    pub physical_id: String,
    pub output_logical_id: String,
}

impl EcrRepo {
    /// `ECRRepo(companion_stack, function_full_path)`.
    pub fn for_function(stack: &CompanionStack, function_full_path: &str) -> Self {
        let path = function_full_path.replace('/', "");
        let md5 = str_checksum(&path);
        let head: String = path.chars().take(52).collect();
        EcrRepo {
            logical_id: format!("{head}{}Repo", &md5[..8]),
            physical_id: format!(
                "{}{}/{}{}repo",
                stack.escaped_parent_stack_name,
                &stack.parent_stack_hash[..8],
                escape(&path),
                &md5[..8]
            ),
            output_logical_id: format!("{head}{}Out", &md5[..8]),
        }
    }

    /// `ECRRepo.get_domain`.
    pub fn domain(region: &str) -> &'static str {
        if region.starts_with("cn-") {
            "amazonaws.com.cn"
        } else {
            "amazonaws.com"
        }
    }

    /// `ECRRepo.get_repo_uri`.
    pub fn repo_uri(&self, account_id: &str, region: &str) -> String {
        format!(
            "{account_id}.dkr.ecr.{region}.{}/{}",
            Self::domain(region),
            self.physical_id
        )
    }
}

/// `CompanionStackBuilder.build()`: `json.dumps(template, indent=2)`.
pub fn build_template(stack: &CompanionStack, repos: &[(String, EcrRepo)]) -> String {
    let mut resources = Map::new();
    let mut outputs = Map::new();
    for (_, repo) in repos {
        resources.insert(
            repo.logical_id.clone(),
            json!({
                "Type": "AWS::ECR::Repository",
                "Properties": {
                    "RepositoryName": repo.physical_id,
                    "Tags": [
                        {"Key": "ManagedStackSource", "Value": "AwsSamCli"},
                        {"Key": "AwsSamCliCompanionStack", "Value": stack.stack_name},
                    ],
                    "RepositoryPolicyText": {
                        "Version": "2012-10-17",
                        "Statement": [{
                            "Sid": "AllowLambdaSLR",
                            "Effect": "Allow",
                            "Principal": {"Service": ["lambda.amazonaws.com"]},
                            "Action": ["ecr:GetDownloadUrlForLayer", "ecr:GetRepositoryPolicy", "ecr:BatchGetImage"],
                        }],
                    },
                },
            }),
        );
        outputs.insert(
            repo.output_logical_id.clone(),
            json!({"Value": format!(
                "!Sub ${{AWS::AccountId}}.dkr.ecr.${{AWS::Region}}.${{AWS::URLSuffix}}/${{{}}}",
                repo.logical_id
            )}),
        );
    }
    // DEFAULT_TEMPLATE_BEGINNER, then `Description`; `add_metadata` stores under "key".
    let t = json!({
        "AWSTemplateFormatVersion": "2010-09-09",
        "Transform": "AWS::Serverless-2016-10-31",
        "Metadata": {"SamCliInfo": SAM_CLI_VERSION, "key": stack.stack_name},
        "Resources": resources,
        "Outputs": outputs,
        "Description": "AWS SAM CLI Managed ECR Repo Stack",
    });
    sam_template::pyjson::dumps(
        &t,
        &sam_template::pyjson::DumpOptions {
            indent: Some("  ".into()),
            ..Default::default()
        },
    )
}

/// `CompanionStackManager`.
pub struct CompanionStackManager {
    pub companion_stack: CompanionStack,
    /// `_builder.repo_mapping`: function full path -> repo, in insertion order.
    repo_mapping: Vec<(String, EcrRepo)>,
    account_id: String,
    region: String,
    s3_bucket: Option<String>,
    s3_prefix: Option<String>,
    clients: CompanionClients,
    console: Console,
    /// Waiter delay (upstream 10 s, 120 attempts).
    pub delay: f64,
}

impl CompanionStackManager {
    pub async fn new(
        stack_name: &str,
        region: &str,
        s3_bucket: Option<String>,
        s3_prefix: Option<String>,
        clients: CompanionClients,
        console: Console,
    ) -> Result<Self> {
        let account_id = clients
            .account
            .account_id()
            .await
            .map_err(|e| raw_client_error("GetCallerIdentity", &e))?;
        Ok(CompanionStackManager {
            companion_stack: CompanionStack::new(stack_name),
            repo_mapping: Vec::new(),
            account_id,
            region: region.into(),
            s3_bucket,
            s3_prefix,
            clients,
            console,
            delay: 10.0,
        })
    }

    /// `set_functions`.
    pub fn set_functions(
        &mut self,
        function_full_paths: &[String],
        image_repositories: &BTreeMap<String, String>,
    ) {
        self.repo_mapping.clear();
        for f in function_full_paths {
            let add = match image_repositories.get(f) {
                None => true,
                Some(uri) => self.is_repo_uri(uri, f),
            };
            if add {
                let repo = EcrRepo::for_function(&self.companion_stack, f);
                match self.repo_mapping.iter_mut().find(|(k, _)| k == f) {
                    Some(e) => e.1 = repo,
                    None => self.repo_mapping.push((f.clone(), repo)),
                }
            }
        }
    }

    /// `get_repository_mapping`.
    pub fn get_repository_mapping(&self) -> BTreeMap<String, String> {
        self.repo_mapping
            .iter()
            .map(|(k, r)| (k.clone(), r.repo_uri(&self.account_id, &self.region)))
            .collect()
    }

    /// `get_repo_uri(ECRRepo(physical_id=...))` of a deployed repository.
    pub fn deployed_repo_uri(&self, repo: &StackResourceSummary) -> String {
        EcrRepo {
            logical_id: repo.logical_resource_id.clone(),
            physical_id: repo.physical_resource_id.clone(),
            output_logical_id: String::new(),
        }
        .repo_uri(&self.account_id, &self.region)
    }

    /// `is_repo_uri`.
    pub fn is_repo_uri(&self, repo_uri: &str, function_full_path: &str) -> bool {
        repo_uri
            == EcrRepo::for_function(&self.companion_stack, function_full_path)
                .repo_uri(&self.account_id, &self.region)
    }

    /// `does_companion_stack_exist`.
    pub async fn does_companion_stack_exist(&self) -> Result<bool> {
        let name = &self.companion_stack.stack_name;
        match self.clients.cloudformation.describe_stacks(name).await {
            Ok(_) => Ok(true),
            Err(AwsError::Service { message, .. })
                if message == format!("Stack with id {name} does not exist") =>
            {
                Ok(false)
            }
            Err(e) => Err(raw_client_error("DescribeStacks", &e)),
        }
    }

    /// `list_deployed_repos`.
    pub async fn list_deployed_repos(&self) -> Result<Vec<StackResourceSummary>> {
        if !self.does_companion_stack_exist().await? {
            return Ok(Vec::new());
        }
        let resources = self
            .clients
            .stacks
            .list_stack_resources(&self.companion_stack.stack_name)
            .await
            .map_err(|e| raw_client_error("ListStackResources", &e))?;
        Ok(resources
            .into_iter()
            .filter(|r| r.resource_type == "AWS::ECR::Repository")
            .collect())
    }

    /// `get_unreferenced_repos`.
    pub async fn get_unreferenced_repos(&self) -> Result<Vec<StackResourceSummary>> {
        if !self.does_companion_stack_exist().await? {
            return Ok(Vec::new());
        }
        let deployed = self.list_deployed_repos().await?;
        Ok(deployed
            .into_iter()
            .filter(|d| {
                !self
                    .repo_mapping
                    .iter()
                    .any(|(_, r)| r.logical_id == d.logical_resource_id)
            })
            .collect())
    }

    /// `delete_unreferenced_repos`.
    pub async fn delete_unreferenced_repos(&self) -> Result<()> {
        for repo in self.get_unreferenced_repos().await? {
            match self
                .clients
                .ecr
                .delete_repository(&repo.physical_resource_id)
                .await
            {
                Ok(()) => {}
                // upstream logs "Image repo [...] not found in companion stack" at debug.
                Err(e) if error_code(&e) == Some("RepositoryNotFoundException") => {}
                Err(e) => return Err(raw_client_error("DeleteRepository", &e)),
            }
        }
        Ok(())
    }

    /// `update_companion_stack`.
    pub async fn update_companion_stack(&self) -> Result<()> {
        if self.repo_mapping.is_empty() {
            return Ok(());
        }
        let name = self.companion_stack.stack_name.clone();
        let template = build_template(&self.companion_stack, &self.repo_mapping);
        let mut uploader = S3Uploader::new(
            self.clients.s3.clone(),
            self.s3_bucket.clone(),
            self.s3_prefix.clone(),
            self.console.clone(),
        );
        uploader.no_progressbar = true;
        let remote = object_name(&md5_hex(template.as_bytes()), Some("template"));
        let url = uploader
            .upload_bytes(template.into_bytes(), &remote)
            .await?;
        let loc = crate::paths::parse_s3_url(&url, true).unwrap_or(crate::paths::S3Location {
            bucket: String::new(),
            key: String::new(),
            version: None,
        });
        let template_url = uploader.to_path_style_s3_url(&loc.key, loc.version.as_deref());
        let caps = vec!["CAPABILITY_AUTO_EXPAND".to_string()];
        let waiter = if self.does_companion_stack_exist().await? {
            self.clients
                .stacks
                .update_stack(&name, &template_url, &caps)
                .await
                .map_err(|e| raw_client_error("UpdateStack", &e))?;
            Waiter::StackUpdateComplete
        } else {
            self.clients
                .stacks
                .create_stack(&name, &template_url, &caps)
                .await
                .map_err(|e| raw_client_error("CreateStack", &e))?;
            Waiter::StackCreateComplete
        };
        wait(
            self.clients.cloudformation.as_ref(),
            waiter,
            &name,
            None,
            self.delay,
            120,
        )
        .await
        .map_err(|e| DeployError::Aws(e.message))
    }

    /// `_delete_companion_stack`.
    async fn delete_companion_stack(&self) -> Result<()> {
        let name = self.companion_stack.stack_name.clone();
        self.clients
            .cloudformation
            .delete_stack(DeleteStackInput {
                stack_name: name.clone(),
                ..Default::default()
            })
            .await
            .map_err(|e| raw_client_error("DeleteStack", &e))?;
        wait(
            self.clients.cloudformation.as_ref(),
            Waiter::StackDeleteComplete,
            &name,
            None,
            self.delay,
            120,
        )
        .await
        .map_err(|e| DeployError::Aws(e.message))
    }

    /// `sync_repos`.
    pub async fn sync_repos(&self) -> Result<()> {
        let has_repo = !self.repo_mapping.is_empty();
        if self.does_companion_stack_exist().await? {
            self.delete_unreferenced_repos().await?;
            if has_repo {
                self.update_companion_stack().await
            } else {
                self.delete_companion_stack().await
            }
        } else if has_repo {
            self.update_companion_stack().await
        } else {
            Ok(())
        }
    }
}

/// Full paths of the template's Image functions (`SamFunctionProvider(...).get_all()` with
/// `packagetype == IMAGE`), root stack only. Like the provider, an Image function whose
/// image is already an ECR URI and that has no `Metadata.DockerContext` is not listed.
pub fn image_function_full_paths(template_file: &str) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(template_file)
        .map_err(|e| sam_common::error::py_oserror(e, template_file))?;
    let doc = sam_template::yaml::load_template(&text, sam_template::LoadMode::Cli)
        .map_err(|e| DeployError::User(e.to_string()))?;
    let global_pt = doc
        .get("Globals")
        .and_then(|g| g.get("Function"))
        .and_then(|f| f.get("PackageType"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut out = Vec::new();
    for (id, r) in doc
        .get("Resources")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        let ty = r.get("Type").and_then(Value::as_str).unwrap_or("");
        let pt = r
            .get("Properties")
            .and_then(|p| p.get("PackageType"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let pt = match ty {
            "AWS::Serverless::Function" => pt.or_else(|| global_pt.clone()),
            "AWS::Lambda::Function" => pt,
            _ => continue,
        };
        if pt.as_deref() != Some("Image") {
            continue;
        }
        // `_is_ecr_uri(ImageUri | Code)` without `Metadata.DockerContext`: skipped (an
        // already-pushed image is not one of the template's buildable functions).
        let props = r.get("Properties");
        let image = match props.and_then(|p| {
            p.get(if ty == "AWS::Lambda::Function" {
                "Code"
            } else {
                "ImageUri"
            })
        }) {
            Some(Value::Object(m)) => m.get("ImageUri").map(|v| crate::exporter::py_str(Some(v))),
            Some(Value::Null) | None => None,
            Some(v) => Some(crate::exporter::py_str(Some(v))),
        };
        let has_context = r
            .get("Metadata")
            .and_then(|m| m.get("DockerContext"))
            .is_some_and(crate::exporter::truthy);
        if image.is_some_and(|i| crate::paths::is_ecr_url(&i)) && !has_context {
            continue;
        }
        out.push(id.clone());
    }
    Ok(out)
}

/// `sync_ecr_stack(template_file, stack_name, region, s3_bucket, s3_prefix,
/// image_repositories)`: sync the template's Image functions with the companion stack and
/// return `image_repositories` with the companion repo URIs added for functions without one.
#[allow(clippy::too_many_arguments)]
pub async fn sync_ecr_stack(
    template_file: &str,
    stack_name: &str,
    region: &str,
    s3_bucket: Option<String>,
    s3_prefix: Option<String>,
    image_repositories: &BTreeMap<String, String>,
    clients: &CompanionClients,
    console: &Console,
) -> Result<BTreeMap<String, String>> {
    let mut repos = image_repositories.clone();
    let mut manager = CompanionStackManager::new(
        stack_name,
        region,
        s3_bucket,
        s3_prefix,
        clients.clone(),
        console.clone(),
    )
    .await?;
    let functions = image_function_full_paths(template_file)?;
    manager.set_functions(&functions, &repos);
    repos.extend(manager.get_repository_mapping());
    manager.sync_repos().await?;
    Ok(repos)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Values computed with upstream's formulas (hashlib.md5) in Python.
    #[test]
    fn names_follow_upstream() {
        let s = CompanionStack::new("sam-app");
        assert_eq!(s.escaped_parent_stack_name, "samapp");
        assert_eq!(s.stack_name, "sam-app-7427b055-CompanionStack");
        let r0 = EcrRepo::for_function(&s, "HelloWorldFunction");
        assert_eq!(r0.logical_id, "HelloWorldFunction19d43fc4Repo");
        assert_eq!(
            r0.physical_id,
            "samapp7427b055/helloworldfunction19d43fc4repo"
        );
        assert_eq!(s.parent_stack_hash, md5_hex(b"sam-app"));
        assert_eq!(
            s.stack_name,
            format!("sam-app-{}-CompanionStack", &md5_hex(b"sam-app")[..8])
        );
        let r = EcrRepo::for_function(&s, "HelloWorldFunction");
        let fh = &md5_hex(b"HelloWorldFunction")[..8];
        assert_eq!(r.logical_id, format!("HelloWorldFunction{fh}Repo"));
        assert_eq!(r.output_logical_id, format!("HelloWorldFunction{fh}Out"));
        assert_eq!(
            r.physical_id,
            format!(
                "samapp{}/helloworldfunction{fh}repo",
                &md5_hex(b"sam-app")[..8]
            )
        );
        assert_eq!(
            r.repo_uri("111122223333", "cn-north-1"),
            format!(
                "111122223333.dkr.ecr.cn-north-1.amazonaws.com.cn/{}",
                r.physical_id
            )
        );
    }

    #[test]
    fn template_is_indented_python_json() {
        let s = CompanionStack::new("sam-app");
        let r = EcrRepo::for_function(&s, "Fn");
        let t = build_template(&s, &[("Fn".into(), r)]);
        assert!(
            t.starts_with("{\n  \"AWSTemplateFormatVersion\": \"2010-09-09\",\n  \"Transform\"")
        );
        assert!(t.ends_with("\"Description\": \"AWS SAM CLI Managed ECR Repo Stack\"\n}"));
    }
}
