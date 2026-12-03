//! `samcli/lib/bootstrap/web_function_code_bucket.py`: the per-stack S3 bucket that holds
//! `AWS::Serverless::WebFunction` code (`sam sync` without `--s3-bucket`). Revisions read
//! their code from S3 for as long as they exist, so it cannot go in the shared managed
//! bucket.

use serde_json::json;

use sam_common::aws::cloudformation::CloudFormationApi;

use crate::error::{DeployError, Result};
use sam_common::console::Console;

/// `CODE_BUCKET_OUTPUT_KEY`.
pub const CODE_BUCKET_OUTPUT_KEY: &str = "WebFunctionCodeBucket";
const WEB_FUNCTION_REVISION_SOURCE_ARN: &str =
    "arn:${AWS::Partition}:lambda:*:${AWS::AccountId}:web-function/*/revision/*";

/// `WebFunctionCodeBucketStack`: (stack name, export name).
pub fn code_bucket_stack(parent_stack_name: &str) -> (String, String) {
    let hash = crate::archive::md5_hex(parent_stack_name.as_bytes());
    let prefix: String = parent_stack_name.chars().take(100).collect();
    let stack = format!("{prefix}-{}-WebFunctionCode", &hash[..8]);
    let export = format!("{stack}-Bucket");
    (stack, export)
}

/// `get_code_bucket_template` (`json.dumps`).
pub fn code_bucket_template(parent_stack_name: &str) -> String {
    let (_, export_name) = code_bucket_stack(parent_stack_name);
    let bucket_arn = json!({"Fn::GetAtt": ["CodeBucket", "Arn"]});
    let objects_arn = json!({"Fn::Sub": "${CodeBucket.Arn}/*"});
    let t = json!({
        "AWSTemplateFormatVersion": "2010-09-09",
        "Description": format!("AWS SAM CLI managed bucket for the Lambda Web Function code of stack {parent_stack_name}"),
        "Resources": {
            "CodeBucket": {
                "Type": "AWS::S3::Bucket",
                "Properties": {
                    "VersioningConfiguration": {"Status": "Enabled"},
                    "BucketEncryption": {
                        "ServerSideEncryptionConfiguration": [
                            {"ServerSideEncryptionByDefault": {"SSEAlgorithm": "AES256"}}
                        ]
                    },
                    "PublicAccessBlockConfiguration": {
                        "BlockPublicAcls": true,
                        "BlockPublicPolicy": true,
                        "IgnorePublicAcls": true,
                        "RestrictPublicBuckets": true,
                    },
                    "Tags": [
                        {"Key": "ManagedStackSource", "Value": "AwsSamCli"},
                        {"Key": "SamCliParentStack", "Value": parent_stack_name},
                    ],
                },
            },
            "CodeBucketPolicy": {
                "Type": "AWS::S3::BucketPolicy",
                "Properties": {
                    "Bucket": {"Ref": "CodeBucket"},
                    "PolicyDocument": {
                        "Version": "2012-10-17",
                        "Statement": [
                            {
                                "Sid": "AllowLambdaWebFunctionCodeAccess",
                                "Effect": "Allow",
                                "Principal": {"Service": "lambda.amazonaws.com"},
                                "Action": ["s3:GetObject", "s3:GetObjectVersion"],
                                "Resource": objects_arn,
                                "Condition": {
                                    "StringEquals": {"aws:SourceAccount": {"Ref": "AWS::AccountId"}},
                                    "ArnLike": {"aws:SourceArn": {"Fn::Sub": WEB_FUNCTION_REVISION_SOURCE_ARN}},
                                },
                            },
                            {
                                "Sid": "DenyInsecureTransport",
                                "Effect": "Deny",
                                "Principal": "*",
                                "Action": "s3:*",
                                "Resource": [bucket_arn, objects_arn],
                                "Condition": {"Bool": {"aws:SecureTransport": "false"}},
                            },
                        ],
                    },
                },
            },
        },
        "Outputs": {CODE_BUCKET_OUTPUT_KEY: {"Value": {"Ref": "CodeBucket"}, "Export": {"Name": export_name}}},
    });
    sam_template::pyjson::dumps(&t, &sam_template::pyjson::DumpOptions::default())
}

/// `manage_web_function_code_bucket`: get or create the stack's code bucket stack; returns
/// the bucket name and its export name.
pub async fn manage_web_function_code_bucket(
    cfn: &dyn CloudFormationApi,
    console: &Console,
    parent_stack_name: &str,
) -> Result<(String, String)> {
    let (stack_name, export_name) = code_bucket_stack(parent_stack_name);
    console.echo(&format!(
        "\n\tLooking for the Lambda Web Function code bucket of stack {parent_stack_name}"
    ));
    let stack = crate::bootstrap::manage_named_stack(
        cfn,
        console,
        &stack_name,
        &code_bucket_template(parent_stack_name),
    )
    .await?;
    let Some(bucket) = crate::bootstrap::stack_output(&stack, CODE_BUCKET_OUTPUT_KEY) else {
        return Err(DeployError::User(format!(
            "Stack {stack_name} exists but has no {CODE_BUCKET_OUTPUT_KEY} output. It was likely not created by the AWS SAM CLI."
        )));
    };
    console.echo(&format!("\tLambda Web Function code bucket: {bucket}"));
    Ok((bucket, export_name))
}

/// `stacks_have_web_functions(stacks, local_code_only=True)` for one template's resources.
pub fn has_local_web_functions(resources: &serde_json::Map<String, serde_json::Value>) -> bool {
    resources.values().any(|r| {
        r["Type"] == "AWS::Serverless::WebFunction"
            && match r.get("Properties").and_then(|p| p.get("CodeUri")) {
                None | Some(serde_json::Value::Null) => true,
                Some(serde_json::Value::String(s)) => !s.starts_with("s3://"),
                _ => false,
            }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        let (stack, export) = code_bucket_stack("m2-sync");
        assert_eq!(stack, "m2-sync-d7fc9e34-WebFunctionCode");
        assert_eq!(export, "m2-sync-d7fc9e34-WebFunctionCode-Bucket");
        // Python sam 1.174.1's template body (sync/gap-web-function's CreateChangeSet).
        let t = code_bucket_template("m2-sync");
        assert_eq!(t.len(), 1591);
        assert_eq!(
            crate::archive::md5_hex(t.as_bytes()),
            "bf965a99cd9c4ab16157919151987341"
        );
    }
}
