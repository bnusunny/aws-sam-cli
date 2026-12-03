//! The managed artifacts bucket: `aws-sam-cli-managed-default`
//! (`samcli/lib/bootstrap/bootstrap.py`, `samcli/lib/utils/managed_cloudformation_stack.py`).

use serde_json::{json, Value};

use sam_common::aws::cloudformation::{
    CloudFormationApi, CreateChangeSetInput, ExecuteChangeSetInput, Stack, Tag,
};

use crate::deployer::{wait, Waiter};
use crate::error::{client_error, DeployError, Result};
use sam_common::console::Console;

pub const SAM_CLI_STACK_NAME: &str = "aws-sam-cli-managed-default";

/// The version written into the managed stack's metadata (upstream `__version__`).
pub const SAM_CLI_VERSION: &str = "1.174.1";

/// `_get_stack_template()`: `json.dumps` of the managed stack template, with
/// `GlobalConfig().installation_id` (created and stored on first use, as upstream does).
pub fn stack_template(installation_id: &str) -> String {
    let join = |tail: Vec<Value>| {
        let mut parts = vec![
            json!("arn:"),
            json!({"Ref": "AWS::Partition"}),
            json!(":s3:::"),
            json!({"Ref": "SamCliSourceBucket"}),
        ];
        parts.extend(tail);
        json!({"Fn::Join": ["", parts]})
    };
    let t = json!({
        "AWSTemplateFormatVersion": "2010-09-09",
        "Transform": "AWS::Serverless-2016-10-31",
        "Description": "Managed Stack for AWS SAM CLI",
        "Metadata": {"SamCliInfo": {"version": SAM_CLI_VERSION, "installationId": installation_id}},
        "Resources": {
            "SamCliSourceBucket": {
                "Type": "AWS::S3::Bucket",
                "Properties": {
                    "PublicAccessBlockConfiguration": {
                        "BlockPublicPolicy": "true",
                        "BlockPublicAcls": "true",
                        "IgnorePublicAcls": "true",
                        "RestrictPublicBuckets": "true"
                    },
                    "BucketEncryption": {
                        "ServerSideEncryptionConfiguration": [
                            {"ServerSideEncryptionByDefault": {"SSEAlgorithm": "aws:kms"}}
                        ]
                    },
                    "VersioningConfiguration": {"Status": "Enabled"},
                    "Tags": [{"Key": "ManagedStackSource", "Value": "AwsSamCli"}]
                }
            },
            "SamCliSourceBucketBucketPolicy": {
                "Type": "AWS::S3::BucketPolicy",
                "Properties": {
                    "Bucket": {"Ref": "SamCliSourceBucket"},
                    "PolicyDocument": {
                        "Statement": [
                            {
                                "Action": ["s3:GetObject"],
                                "Effect": "Allow",
                                "Resource": join(vec![json!("/*")]),
                                "Principal": {"Service": "serverlessrepo.amazonaws.com"},
                                "Condition": {"StringEquals": {"aws:SourceAccount": {"Ref": "AWS::AccountId"}}}
                            },
                            {
                                "Action": ["s3:*"],
                                "Effect": "Deny",
                                "Resource": [join(vec![]), join(vec![json!("/*")])],
                                "Principal": "*",
                                "Condition": {"Bool": {"aws:SecureTransport": "false"}}
                            }
                        ]
                    }
                }
            }
        },
        "Outputs": {"SourceBucket": {"Value": {"Ref": "SamCliSourceBucket"}}}
    });
    sam_template::pyjson::dumps(&t, &sam_template::pyjson::DumpOptions::default())
}

/// `_check_sanity_of_stack`.
fn check_sanity(stack: &Stack) -> Result<()> {
    let (Some(tags), Some(_)) = (&stack.tags, &stack.outputs) else {
        return Err(DeployError::User(format!(
            "Stack {} is missing Tags and/or Outputs information and therefore not in a healthy state (Current state:{}). Failing as the stack was likely not created by the AWS SAM CLI",
            stack.stack_name, stack.stack_status
        )));
    };
    match tags.iter().find(|t| t.key == "ManagedStackSource") {
        Some(t) if t.value == "AwsSamCli" => Ok(()),
        Some(t) => Err(DeployError::User(format!(
            "Stack {} ManagedStackSource tag shows {} which does not match the AWS SAM CLI generated tag value of AwsSamCli. Failing as the stack was likely not created by the AWS SAM CLI.",
            stack.stack_name, t.value
        ))),
        None => Err(DeployError::User(format!(
            "Stack  {} exists, but the ManagedStackSource tag is missing. Failing as the stack was likely not created by the AWS SAM CLI.",
            stack.stack_name
        ))),
    }
}

fn output(stack: &Stack, key: &str) -> Option<String> {
    stack
        .outputs
        .as_ref()?
        .iter()
        .find(|o| o.output_key == key)
        .and_then(|o| o.output_value.clone())
}

/// `manage_stack(profile, region)`: describe the managed stack, creating it (change set
/// `InitialCreation`, `CAPABILITY_IAM`, waiters at 15 s x 60) when missing. Returns the
/// `SourceBucket` output.
/// `manage_stack`; `app_dir` is `GlobalConfig.config_dir` (where the installation id lives).
pub async fn manage_stack(
    cfn: &dyn CloudFormationApi,
    console: &Console,
    app_dir: &std::path::Path,
) -> Result<String> {
    let template = stack_template(&crate::sync::installation_id(app_dir));
    let stack = manage_named_stack(cfn, console, SAM_CLI_STACK_NAME, &template).await?;
    output(&stack, "SourceBucket").ok_or_else(|| {
        DeployError::User(format!(
            "Stack {SAM_CLI_STACK_NAME} exists, but is missing the managed source bucket key. Failing as this stack was likely not created by the AWS SAM CLI."
        ))
    })
}

/// `managed_cloudformation_stack._create_or_get_stack`: describe `stack_name`, creating
/// it from `template_body` when missing; either way it must carry the SAM CLI tag.
pub async fn manage_named_stack(
    cfn: &dyn CloudFormationApi,
    console: &Console,
    stack_name: &str,
    template_body: &str,
) -> Result<Stack> {
    match cfn.describe_stacks(stack_name).await {
        Ok(stacks) if !stacks.is_empty() => {
            let s = stacks[0].clone();
            check_sanity(&s)?;
            Ok(s)
        }
        _ => {
            let s = create_stack(cfn, console, stack_name, template_body)
                .await
                .map_err(|e| match e {
                    DeployError::User(_) => e,
                    other => DeployError::ManagedStack(other.to_string()),
                })?;
            check_sanity(&s)?;
            Ok(s)
        }
    }
}

/// A stack output's value.
pub fn stack_output(stack: &Stack, key: &str) -> Option<String> {
    output(stack, key)
}

async fn create_stack(
    cfn: &dyn CloudFormationApi,
    console: &Console,
    stack_name: &str,
    template_body: &str,
) -> Result<Stack> {
    console.echo("\tCreating the required resources...");
    let resp = cfn
        .create_change_set(CreateChangeSetInput {
            change_set_name: "InitialCreation".into(),
            stack_name: stack_name.into(),
            template_body: Some(template_body.to_owned()),
            change_set_type: "CREATE".into(),
            tags: vec![Tag {
                key: "ManagedStackSource".into(),
                value: "AwsSamCli".into(),
            }],
            capabilities: Some(vec!["CAPABILITY_IAM".into()]),
            parameters: Vec::new(),
            ..Default::default()
        })
        .await
        .map_err(|e| DeployError::Aws(client_error("CreateChangeSet", &e)))?;
    wait(
        cfn,
        Waiter::ChangeSetCreateComplete,
        stack_name,
        Some("InitialCreation"),
        15.0,
        60,
    )
    .await
    .map_err(|e| DeployError::Aws(e.message))?;
    cfn.execute_change_set(ExecuteChangeSetInput {
        change_set_name: "InitialCreation".into(),
        stack_name: stack_name.into(),
        disable_rollback: None,
    })
    .await
    .map_err(|e| DeployError::Aws(client_error("ExecuteChangeSet", &e)))?;
    wait(
        cfn,
        Waiter::StackCreateComplete,
        &resp.stack_id,
        None,
        15.0,
        60,
    )
    .await
    .map_err(|e| DeployError::Aws(e.message))?;
    let stacks = cfn
        .describe_stacks(stack_name)
        .await
        .map_err(|e| DeployError::Aws(client_error("DescribeStacks", &e)))?;
    console.echo("\tSuccessfully created!");
    stacks
        .into_iter()
        .next()
        .ok_or_else(|| DeployError::Aws(format!("Stack {stack_name} not found after creation")))
}

/// `print_managed_s3_bucket_info`.
pub fn print_managed_s3_bucket_info(bucket: &str, console: &Console) {
    console.echo(&format!("\n\tManaged S3 bucket: {bucket}"));
    console.echo("\tAuto resolution of buckets can be turned off by setting resolve_s3=False");
    console.echo("\tTo use a specific S3 bucket, set --s3-bucket=<bucket_name>");
    console.echo("\tAbove settings can be stored in samconfig.toml");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_is_python_json() {
        let t = stack_template("7b7d4db7-2f54-45ba-bf2f-a2cbc9e74a34");
        assert!(t.starts_with("{\"AWSTemplateFormatVersion\": \"2010-09-09\", \"Transform\": "));
        assert!(t.contains("\"installationId\": \"7b7d4db7-2f54-45ba-bf2f-a2cbc9e74a34\""));
    }

    #[test]
    fn installation_id_is_created_once_and_kept() {
        // The real ~/.aws-sam is only stat'ed here: it must not change.
        let real =
            std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".aws-sam");
        let state = || {
            let m = |p: &std::path::Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
            (real.exists(), m(&real), m(&real.join("metadata.json")))
        };
        let before = state();
        let d = tempfile::tempdir().unwrap();
        let id = crate::sync::installation_id(d.path());
        assert_eq!(id.len(), 36);
        assert_eq!(crate::sync::installation_id(d.path()), id);
        // An existing id (and the rest of metadata.json) is kept.
        std::fs::write(
            d.path().join("metadata.json"),
            "{\"installationId\": \"abc\", \"telemetryEnabled\": false}",
        )
        .unwrap();
        assert_eq!(crate::sync::installation_id(d.path()), "abc");
        assert_eq!(state(), before, "the real ~/.aws-sam was touched");
    }
}
