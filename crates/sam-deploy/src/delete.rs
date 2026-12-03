//! `sam delete` (`samcli/commands/delete/delete_context.py`, `samcli/lib/delete/cfn_utils.py`):
//! delete the stack, the artifacts its template points at, the template file or the
//! whole `--s3-prefix`, and the ECR companion stack.
//!
//! Not ported: the Lambda Web Function code-bucket stack cleanup.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{Map, Value};

use sam_common::aws::cloudformation::{CloudFormationApi, DeleteStackInput, DeploymentConfig};
use sam_common::aws::ecr::EcrApi;
use sam_common::aws::s3::S3Api;

use crate::archive;
use crate::deployer::{wait, Waiter};
use crate::error::{client_error, DeployError, Result};
use crate::exporter::{self, ExportContext};
use crate::uploaders::{object_name, CodeSigner, EcrUploader, S3Uploader, Uploaders};
use sam_common::console::Console;

/// `sam delete` options.
#[derive(Debug, Clone, Default)]
pub struct DeleteOptions {
    /// `--stack-name` (required here: prompting for it is the CLI's job).
    pub stack_name: String,
    /// The resolved region (printed in prompts and messages).
    pub region: String,
    /// `--no-prompts`.
    pub no_prompts: bool,
    pub s3_bucket: Option<String>,
    pub s3_prefix: Option<String>,
    /// `--express`.
    pub express: bool,
}

#[derive(Clone)]
pub struct DeleteClients {
    pub cloudformation: Arc<dyn CloudFormationApi>,
    pub s3: Arc<dyn S3Api>,
    pub ecr: Arc<dyn EcrApi>,
}

/// How `delete` ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteOutcome {
    Deleted,
    /// The user declined the first prompt.
    Declined,
    /// The stack does not exist.
    NotFound,
}

/// `CompanionStack(parent).stack_name`: `<parent[:104]>-<md5(parent)[:8]>-CompanionStack`.
pub fn companion_stack_name(parent: &str) -> String {
    let head: String = parent.chars().take(104).collect();
    format!(
        "{head}-{}-CompanionStack",
        &archive::md5_hex(parent.as_bytes())[..8]
    )
}

/// `CfnUtils`.
pub struct CfnUtils {
    pub cfn: Arc<dyn CloudFormationApi>,
}

impl CfnUtils {
    /// `can_delete_stack`.
    pub async fn can_delete_stack(&self, stack_name: &str) -> Result<bool> {
        match self.cfn.describe_stacks(stack_name).await {
            Ok(stacks) => match stacks.first() {
                None => Ok(false),
                Some(s) if s.enable_termination_protection => {
                    Err(DeployError::StackProtectionEnabled(stack_name.into()))
                }
                Some(_) => Ok(true),
            },
            Err(e) => {
                let msg = client_error("DescribeStacks", &e);
                if msg.contains(&format!("Stack with id {stack_name} does not exist")) {
                    Ok(false)
                } else {
                    Err(DeployError::StackFetch {
                        stack_name: stack_name.into(),
                        msg,
                    })
                }
            }
        }
    }

    /// `get_stack_template(stack_name, stage)`: falls back to the first change set's
    /// template when the stack has none (a stack still in `REVIEW_IN_PROGRESS`).
    pub async fn get_stack_template(&self, stack_name: &str, stage: &str) -> Result<String> {
        let fetch_err = |msg: String| DeployError::FetchTemplateFailed {
            stack_name: stack_name.into(),
            msg,
        };
        let mut body = self
            .cfn
            .get_template(stack_name, stage, None)
            .await
            .map_err(|e| fetch_err(client_error("GetTemplate", &e)))?;
        if body.is_empty() {
            let sets = self.cfn.list_change_sets(stack_name).await.map_err(|e| {
                fetch_err(format!(
                    "Failed to fetch change sets for stack: {stack_name}, {}",
                    client_error("ListChangeSets", &e)
                ))
            })?;
            let Some(first) = sets.first() else {
                return Err(fetch_err(
                    "Failed to find a change set to fetch the template".into(),
                ));
            };
            body = self
                .cfn
                .get_template(stack_name, stage, Some(&first.change_set_name))
                .await
                .map_err(|e| fetch_err(client_error("GetTemplate", &e)))?;
        }
        Ok(body)
    }

    /// `delete_stack(stack_name, retain_resources, deployment_config)`.
    pub async fn delete_stack(
        &self,
        stack_name: &str,
        retain: &[String],
        express: bool,
    ) -> Result<()> {
        self.cfn
            .delete_stack(DeleteStackInput {
                stack_name: stack_name.into(),
                retain_resources: retain.to_vec(),
                deployment_config: express.then(|| DeploymentConfig {
                    mode: "EXPRESS".into(),
                    disable_rollback: None,
                }),
            })
            .await
            .map_err(|e| DeployError::DeleteFailed {
                stack_name: stack_name.into(),
                msg: client_error("DeleteStack", &e),
                stack_status: None,
            })
    }

    /// `wait_for_delete`.
    pub async fn wait_for_delete(&self, stack_name: &str) -> Result<()> {
        match wait(
            self.cfn.as_ref(),
            Waiter::StackDeleteComplete,
            stack_name,
            None,
            30.0,
            120,
        )
        .await
        {
            Ok(()) => Ok(()),
            Err(e) => {
                let status = e.status_reason.clone().unwrap_or_default();
                if e.message.contains("DELETE_FAILED") {
                    Err(DeployError::CfDeleteFailedStatus {
                        stack_name: stack_name.into(),
                        msg: format!("ex: {}", e.message),
                        stack_status: Some(status),
                    })
                } else {
                    Err(DeployError::DeleteFailed {
                        stack_name: stack_name.into(),
                        msg: format!("ex: {}", e.message),
                        stack_status: Some(status),
                    })
                }
            }
        }
    }
}

fn parse_template(text: &str) -> Result<Map<String, Value>> {
    match sam_template::yaml::load_template(text, sam_template::LoadMode::Cli) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Ok(Map::new()),
        Err(e) => Err(DeployError::Template(e.to_string())),
    }
}

struct Ctx<'a> {
    opts: &'a DeleteOptions,
    console: &'a Console,
    cfn: CfnUtils,
    export: ExportContext,
}

impl Ctx<'_> {
    fn ecr_repos_prompts(&self, template: &Map<String, Value>) -> Vec<String> {
        let mut retain = Vec::new();
        if !self.opts.no_prompts {
            for (id, name) in exporter::get_ecr_repos(template) {
                let q = format!(
                    "\tECR repository {} may not be empty. Do you want to delete the repository and all the images in it ?",
                    name.as_deref().unwrap_or("None")
                );
                if !self.console.confirm(&q) {
                    retain.push(id);
                }
            }
        }
        retain
    }

    async fn delete_and_retry(&self, stack: &str, retain: &[String]) -> Result<()> {
        self.cfn.delete_stack(stack, &[], self.opts.express).await?;
        match self.cfn.wait_for_delete(stack).await {
            Err(DeployError::CfDeleteFailedStatus { .. }) => {
                self.cfn
                    .delete_stack(stack, retain, self.opts.express)
                    .await?;
                self.cfn.wait_for_delete(stack).await
            }
            other => other,
        }
    }

    async fn delete_ecr_companion_stack(&self, companion: &str) -> Result<()> {
        self.console
            .echo(&format!("\tFound ECR Companion Stack {companion}"));
        let ok = self.opts.no_prompts
            || self.console.confirm(&format!(
                "\tDo you want to delete the ECR companion stack {companion} in the region {} ?",
                self.opts.region
            ));
        if !ok {
            return Ok(());
        }
        let text = self.cfn.get_stack_template(companion, "Original").await?;
        let template = parse_template(&text)?;
        let retain = self.ecr_repos_prompts(&template);
        exporter::delete_artifacts(&self.export, &template, &retain).await?;
        self.console
            .echo(&format!("\t- Deleting ECR Companion Stack {companion}"));
        self.delete_and_retry(companion, &retain).await
    }

    async fn delete(&mut self) -> Result<()> {
        let stack = self.opts.stack_name.clone();
        let cf_template = self.cfn.get_stack_template(&stack, "Original").await?;
        let template_file_name =
            object_name(&archive::md5_hex(cf_template.as_bytes()), Some("template"));
        let template = parse_template(&cf_template)?;
        if self.export.uploaders.s3.bucket_name.is_none() {
            let (bucket, prefix) = exporter::get_s3_info(&template);
            self.export.uploaders.s3.bucket_name = bucket;
            self.export.uploaders.s3.prefix = prefix;
        }
        let has_bucket = self.export.uploaders.s3.bucket_name.is_some();
        let has_prefix = self
            .export
            .uploaders
            .s3
            .prefix
            .as_deref()
            .is_some_and(|p| !p.is_empty());
        // s3_prompts
        let (mut delete_folder, mut delete_template_file) = (false, false);
        if !self.opts.no_prompts && has_bucket {
            if has_prefix {
                delete_folder = self.console.confirm(&format!(
                    "\tAre you sure you want to delete the folder {} in S3 which contains the artifacts?",
                    self.export.uploaders.s3.prefix.clone().unwrap_or_default()
                ));
            }
            if !delete_folder {
                delete_template_file = self.console.confirm(&format!(
                    "\tDo you want to delete the template file {template_file_name} in S3?"
                ));
            }
        } else if has_bucket {
            if has_prefix {
                delete_folder = true;
            } else {
                delete_template_file = true;
            }
        }
        let retain = self.ecr_repos_prompts(&template);
        let companion = companion_stack_name(&stack);
        if self.cfn.can_delete_stack(&companion).await? {
            self.delete_ecr_companion_stack(&companion).await?;
        }
        exporter::delete_artifacts(&self.export, &template, &retain).await?;
        if delete_template_file {
            self.export
                .uploaders
                .s3
                .delete_artifact(&template_file_name, false)
                .await?;
        } else if delete_folder {
            self.export.uploaders.s3.delete_prefix_artifacts().await?;
        }
        self.console
            .echo(&format!("\t- Deleting Cloudformation stack {stack}"));
        self.delete_and_retry(&stack, &retain).await?;
        if !has_bucket {
            self.console.echo("\nWarning: Cannot resolve s3 bucket information from command options , local config file or cloudformation template. Please use --s3-bucket next time and delete s3 files manually if required.");
        }
        Ok(())
    }
}

/// `sam delete`.
pub async fn delete(
    opts: &DeleteOptions,
    clients: &DeleteClients,
    console: &Console,
) -> Result<DeleteOutcome> {
    if opts.stack_name.is_empty() {
        return Err(DeployError::Usage(
            "Missing option '--stack-name', provide a stack name that needs to be deleted.".into(),
        ));
    }
    let s3 = S3Uploader::new(
        clients.s3.clone(),
        opts.s3_bucket.clone(),
        opts.s3_prefix.clone(),
        console.clone(),
    );
    let ecr = EcrUploader::new(
        Some(clients.ecr.clone()),
        None,
        None,
        BTreeMap::new(),
        console.clone(),
    );
    let mut ctx = Ctx {
        opts,
        console,
        cfn: CfnUtils {
            cfn: clients.cloudformation.clone(),
        },
        export: ExportContext {
            uploaders: Uploaders {
                s3,
                ecr,
                web_function: None,
            },
            code_signer: CodeSigner::default(),
            cwd: "/".into(),
            console: console.clone(),
            language_extensions: false,
        },
    };
    if !opts.no_prompts
        && !console.confirm(&format!(
            "\tAre you sure you want to delete the stack {} in the region {} ?",
            opts.stack_name, opts.region
        ))
    {
        return Ok(DeleteOutcome::Declined);
    }
    if !ctx.cfn.can_delete_stack(&opts.stack_name).await? {
        console.echo(&format!(
            "Error: The input stack {} does not exist on Cloudformation in the region {}",
            opts.stack_name, opts.region
        ));
        return Ok(DeleteOutcome::NotFound);
    }
    ctx.delete().await?;
    console.echo("\nDeleted successfully");
    if opts.express {
        console.echo("Deleted with CloudFormation Express mode. Some resources may still be removing in the background.");
    }
    Ok(DeleteOutcome::Deleted)
}

#[cfg(test)]
mod tests {
    use super::*;

    // tests/unit/lib/bootstrap/companion_stack/test_companion_stack_builder.py naming
    #[test]
    fn companion_name() {
        let n = companion_stack_name("sam-app");
        assert!(n.starts_with("sam-app-") && n.ends_with("-CompanionStack"));
        assert_eq!(n.len(), "sam-app".len() + 1 + 8 + "-CompanionStack".len());
    }

    use sam_common::aws::cloudformation::ReplayCloudFormation;
    use serde_json::json;

    fn utils(exchanges: serde_json::Value) -> (CfnUtils, Arc<ReplayCloudFormation>) {
        let r = Arc::new(
            ReplayCloudFormation::from_json(&json!({ "exchanges": exchanges }).to_string())
                .unwrap(),
        );
        (CfnUtils { cfn: r.clone() }, r)
    }

    // tests/unit/lib/delete/test_cfn_utils.py::test_cf_utils_get_stack_template_with_changeset
    #[tokio::test]
    async fn template_falls_back_to_the_first_change_set() {
        let (u, r) = utils(json!([
            {"operation": "GetTemplate", "request": {"StackName": "s", "TemplateStage": "Original"}, "response": {"TemplateBody": ""}},
            {"operation": "ListChangeSets", "request": {"StackName": "s"}, "response": {"Summaries": [{"ChangeSetName": "cs1"}, {"ChangeSetName": "cs2"}]}},
            {"operation": "GetTemplate", "request": {"StackName": "s", "TemplateStage": "Original", "ChangeSetName": "cs1"}, "response": {"TemplateBody": "{}"}}
        ]));
        assert_eq!(u.get_stack_template("s", "Original").await.unwrap(), "{}");
        r.finish().unwrap();
        let (u, _) = utils(json!([
            {"operation": "GetTemplate", "request": {}, "response": {"TemplateBody": ""}},
            {"operation": "ListChangeSets", "request": {}, "response": {"Summaries": []}}
        ]));
        assert_eq!(
            u.get_stack_template("s", "Original").await.unwrap_err().to_string(),
            "Failed to fetch the template for the stack: s, Failed to find a change set to fetch the template"
        );
    }

    // test_cfn_utils.py: can_delete_stack / wait_for_delete error mapping
    #[tokio::test(start_paused = true)]
    async fn stack_checks_and_delete_waiter() {
        let (u, _) = utils(json!([
            {"operation": "DescribeStacks", "request": {}, "error": {"Code": "ValidationError", "Message": "Stack with id s does not exist"}},
            {"operation": "DescribeStacks", "request": {}, "error": {"Code": "Throttling", "Message": "Rate exceeded"}}
        ]));
        assert!(!u.can_delete_stack("s").await.unwrap());
        assert_eq!(
            u.can_delete_stack("s").await.unwrap_err().to_string(),
            "Failed to complete an API call to fetch stack information for s: An error occurred (Throttling) when calling the DescribeStacks operation: Rate exceeded"
        );
        let (u, _) = utils(json!([
            {"operation": "DescribeStacks", "request": {}, "response": {"Stacks": [{"StackName": "s", "StackStatus": "DELETE_FAILED", "StackStatusReason": "bucket not empty"}]}}
        ]));
        let e = u.wait_for_delete("s").await.unwrap_err();
        assert!(matches!(e, DeployError::CfDeleteFailedStatus { .. }));
        assert_eq!(
            e.to_string(),
            "Stack s could not be deleted as it encountered DELETE_FAILED, msg: ex: Waiter StackDeleteComplete failed: Waiter encountered a terminal failure state: For expression \"Stacks[].StackStatus\" we matched expected path: \"DELETE_FAILED\" at least once, status: bucket not empty"
        );
    }
}
