//! `package()`, `deploy()` and `delete()` end to end against the in-memory S3/ECR and the
//! CloudFormation simulator (no network), covering the flags upstream's
//! `test_deploy_context.py`, `test_delete_context.py` and `test_package_context.py`
//! exercise. One test replays a hand-authored recording of the managed-bucket bootstrap.

use std::sync::Arc;

use indexmap::IndexMap;
use serde_json::json;

use sam_common::aws::cloudformation::{
    InMemoryCloudFormation, ReplayCloudFormation, Stack, StackOutput, Tag,
};
use sam_common::aws::ecr::InMemoryEcr;
use sam_common::aws::s3::{InMemoryS3, S3Call};
use sam_common::console::Console;
use sam_deploy::delete::{DeleteClients, DeleteOptions, DeleteOutcome};
use sam_deploy::deploy::{DeployClients, DeployOptions, DeployOutcome};
use sam_deploy::deployer::{FailureMode, FixedClock};
use sam_deploy::package::{Clients, PackageOptions};
use sam_deploy::{paths, DeployError};

const TEMPLATE: &str = r#"AWSTemplateFormatVersion: '2010-09-09'
Transform: AWS::Serverless-2016-10-31
Parameters:
  Stage:
    Type: String
  Secret:
    Type: String
    NoEcho: true
Resources:
  HelloWorldFunction:
    Type: AWS::Serverless::Function
    Properties:
      CodeUri: hello_world/
      Handler: app.lambda_handler
      Runtime: python3.12
      Events:
        HelloWorld:
          Type: Api
          Properties:
            Path: /hello
            Method: get
Outputs:
  Api:
    Value: !Sub "https://${ServerlessRestApi}.execute-api.${AWS::Region}.amazonaws.com/Prod/hello/"
"#;

/// The real `~/.aws-sam` (`GlobalConfig.config_dir` of the test process's HOME): whether
/// it exists, and the mtimes of the dir and its `metadata.json`. Only stat'ed, never read.
fn real_app_dir_state() -> (
    bool,
    Option<std::time::SystemTime>,
    Option<std::time::SystemTime>,
) {
    let dir =
        std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".aws-sam");
    let mtime = |p: &std::path::Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    (dir.exists(), mtime(&dir), mtime(&dir.join("metadata.json")))
}

/// Tests that reach the managed stack use a temp app dir; the real one must not change.
fn assert_real_app_dir_untouched(
    before: &(
        bool,
        Option<std::time::SystemTime>,
        Option<std::time::SystemTime>,
    ),
) {
    assert_eq!(
        &real_app_dir_state(),
        before,
        "the real ~/.aws-sam was touched"
    );
}

struct App {
    dir: tempfile::TempDir,
    s3: Arc<InMemoryS3>,
    cfn: Arc<InMemoryCloudFormation>,
}

fn app() -> App {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("hello_world")).unwrap();
    std::fs::write(
        dir.path().join("hello_world/app.py"),
        "def lambda_handler(e, c):\n    return {}\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("template.yaml"), TEMPLATE).unwrap();
    let s3 = Arc::new(InMemoryS3::new("us-east-1").with_bucket("bucket"));
    App {
        dir,
        cfn: Arc::new(InMemoryCloudFormation::new().with_s3(s3.clone())),
        s3,
    }
}

impl App {
    fn cwd(&self) -> String {
        paths::path_str(self.dir.path())
    }

    fn clients(&self) -> DeployClients {
        let mut c = DeployClients::new(Clients::s3_only(self.s3.clone()), self.cfn.clone());
        c.clock = Arc::new(FixedClock(1_714_979_289_000_000));
        c
    }

    fn opts(&self) -> DeployOptions {
        let mut p = IndexMap::new();
        p.insert("Stage".to_string(), "Prod".to_string());
        p.insert("Secret".to_string(), "hunter2".to_string());
        let mut tags = IndexMap::new();
        tags.insert("team".to_string(), "sam".to_string());
        DeployOptions {
            template_file: "template.yaml".into(),
            stack_name: "sam-app".into(),
            s3_bucket: Some("bucket".into()),
            s3_prefix: Some("sam-app".into()),
            parameter_overrides: p,
            capabilities: Some(vec!["CAPABILITY_IAM".into()]),
            tags,
            region: Some("us-east-1".into()),
            poll_delay: Some(0.01),
            no_progressbar: true,
            cwd: Some(self.cwd()),
            app_dir: Some(self.dir.path().join("app-dir")),
            ..DeployOptions::default()
        }
    }

    fn create_change_set_request(&self) -> serde_json::Value {
        self.cfn
            .calls()
            .into_iter()
            .rev()
            .find(|(op, _)| op == "CreateChangeSet")
            .map(|(_, r)| r)
            .unwrap()
    }
}

#[tokio::test(start_paused = true)]
async fn deploy_creates_the_stack_with_overrides_capabilities_and_tags() {
    let a = app();
    let console = Console::capture([]);
    let out = sam_deploy::deploy(&a.opts(), &a.clients(), &console)
        .await
        .unwrap();
    assert!(matches!(out, DeployOutcome::Deployed { .. }));
    assert_eq!(
        a.cfn.stack("sam-app").unwrap().stack_status,
        "CREATE_COMPLETE"
    );
    let req = a.create_change_set_request();
    assert_eq!(req["ChangeSetType"], "CREATE");
    assert_eq!(req["ChangeSetName"], "samcli-deploy1714979289");
    assert_eq!(
        req["Description"],
        "Created by SAM CLI at 2024-05-06T07:08:09+00:00 UTC"
    );
    assert_eq!(req["Capabilities"], json!(["CAPABILITY_IAM"]));
    assert_eq!(req["Tags"], json!([{"Key": "team", "Value": "sam"}]));
    assert_eq!(
        req["Parameters"],
        json!([{"ParameterKey": "Stage", "ParameterValue": "Prod"}, {"ParameterKey": "Secret", "ParameterValue": "hunter2"}])
    );
    // With a bucket the template goes to S3 and the change set points at it.
    assert!(req.get("TemplateBody").is_none());
    let url = req["TemplateURL"].as_str().unwrap();
    assert!(
        url.starts_with("https://s3.us-east-1.amazonaws.com/bucket/sam-app/")
            && url.ends_with(".template"),
        "{url}"
    );
    let keys = a.s3.keys("bucket");
    assert_eq!(keys.len(), 2, "{keys:?}"); // code zip + template
    let stdout = console.stdout();
    assert!(stdout.contains("\tStack name                   : sam-app\n"));
    assert!(stdout.contains(
        "\tParameter overrides          : {\"Stage\": \"Prod\", \"Secret\": \"*****\"}\n"
    ));
    assert!(stdout.contains("\tCapabilities                 : [\"CAPABILITY_IAM\"]\n"));
    assert!(stdout.contains("HelloWorldFunction has no authentication.\n"));
    assert!(stdout.contains("+ Add                    HelloWorldFunction"));
    assert!(stdout.contains("\nSuccessfully created/updated stack - sam-app in us-east-1\n"));
    let exec = a
        .cfn
        .calls()
        .into_iter()
        .find(|(op, _)| op == "ExecuteChangeSet")
        .unwrap()
        .1;
    assert_eq!(exec["DisableRollback"], json!(false));
}

#[tokio::test(start_paused = true)]
async fn redeploying_the_same_template_is_an_empty_change_set() {
    let a = app();
    let console = Console::capture([]);
    sam_deploy::deploy(&a.opts(), &a.clients(), &console)
        .await
        .unwrap();
    let err = sam_deploy::deploy(&a.opts(), &a.clients(), &console)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "No changes to deploy. Stack sam-app is up to date"
    );
    // The update dropped UsePreviousValue for parameters the stack does not know: none
    // here, every parameter is overridden.
    assert_eq!(a.create_change_set_request()["ChangeSetType"], "UPDATE");

    let mut opts = a.opts();
    opts.fail_on_empty_changeset = false;
    let console = Console::capture([]);
    let out = sam_deploy::deploy(&opts, &a.clients(), &console)
        .await
        .unwrap();
    assert_eq!(out, DeployOutcome::NoChanges);
    assert!(console
        .stdout()
        .ends_with("No changes to deploy. Stack sam-app is up to date\n"));
}

#[tokio::test(start_paused = true)]
async fn no_execute_changeset_stops_after_the_change_set() {
    let a = app();
    let mut opts = a.opts();
    opts.no_execute_changeset = true;
    let out = sam_deploy::deploy(&opts, &a.clients(), &Console::capture([]))
        .await
        .unwrap();
    assert!(matches!(out, DeployOutcome::ChangesetCreated { .. }));
    assert_eq!(
        a.cfn.stack("sam-app").unwrap().stack_status,
        "REVIEW_IN_PROGRESS"
    );
    assert!(!a.cfn.operations().contains(&"ExecuteChangeSet".to_string()));
}

#[tokio::test(start_paused = true)]
async fn confirm_changeset_declined_does_not_execute() {
    let a = app();
    let mut opts = a.opts();
    opts.confirm_changeset = true;
    let console = Console::capture([false]);
    let out = sam_deploy::deploy(&opts, &a.clients(), &console)
        .await
        .unwrap();
    assert!(matches!(out, DeployOutcome::Declined { .. }));
    assert!(console
        .stdout()
        .contains("Previewing CloudFormation changeset before deployment\n"));
    assert!(!a.cfn.operations().contains(&"ExecuteChangeSet".to_string()));
}

#[tokio::test(start_paused = true)]
async fn failed_create_with_on_failure_delete_removes_the_stack() {
    let a = app();
    a.cfn.fail_next_execute(
        "ROLLBACK_COMPLETE",
        "The following resource(s) failed to create: [HelloWorldFunction].",
    );
    let mut opts = a.opts();
    opts.on_failure = FailureMode::Delete;
    let err = sam_deploy::deploy(&opts, &a.clients(), &Console::capture([]))
        .await
        .unwrap_err();
    assert!(matches!(err, DeployError::DeployFailed { .. }), "{err}");
    assert!(err
        .to_string()
        .contains("we matched expected path: \"ROLLBACK_COMPLETE\" at least once"));
    assert!(a.cfn.stack("sam-app").is_none(), "stack deleted");
    assert!(a.cfn.operations().contains(&"DeleteStack".to_string()));
}

#[tokio::test(start_paused = true)]
async fn express_mode_sends_deployment_config() {
    let a = app();
    let mut opts = a.opts();
    opts.express = true;
    opts.disable_rollback = true;
    let console = Console::capture([]);
    sam_deploy::deploy(&opts, &a.clients(), &console)
        .await
        .unwrap();
    assert_eq!(
        a.create_change_set_request()["DeploymentConfig"],
        json!({"Mode": "EXPRESS", "DisableRollback": true})
    );
    let exec = a
        .cfn
        .calls()
        .into_iter()
        .find(|(op, _)| op == "ExecuteChangeSet")
        .unwrap()
        .1;
    assert!(exec.get("DisableRollback").is_none());
    assert!(console
        .stdout()
        .contains("Deployed with CloudFormation Express mode."));
}

#[tokio::test(start_paused = true)]
async fn templates_over_51200_bytes_need_a_bucket() {
    let a = app();
    let big = format!("{TEMPLATE}Description: {}\n", "x".repeat(52_000));
    std::fs::write(a.dir.path().join("template.yaml"), big).unwrap();
    let mut opts = a.opts();
    opts.s3_bucket = None;
    let clients = a.clients();
    // Packaging needs a bucket too; give package one and deploy none by packaging
    // first, then deploying the packaged template without a bucket.
    let console = Console::capture([]);
    let popts = PackageOptions {
        template_file: "template.yaml".into(),
        s3_bucket: Some("bucket".into()),
        output_template_file: Some(paths::path_str(&a.dir.path().join("packaged.yaml"))),
        no_progressbar: true,
        cwd: Some(a.cwd()),
        ..PackageOptions::default()
    };
    sam_deploy::package(&popts, &clients.package, &console)
        .await
        .unwrap();
    opts.template_file = "packaged.yaml".into();
    let err = sam_deploy::deploy(&opts, &clients, &console)
        .await
        .unwrap_err();
    assert_eq!(err, DeployError::DeployBucketRequired);
}

#[tokio::test(start_paused = true)]
async fn resolve_s3_uses_the_managed_stack_bucket() {
    let real = real_app_dir_state();
    let a = app();
    let s3 = Arc::new(
        InMemoryS3::new("us-east-1")
            .with_bucket("aws-sam-cli-managed-default-samclisourcebucket-1"),
    );
    let cfn = Arc::new(InMemoryCloudFormation::new().with_s3(s3.clone()).with_stack(
        Stack {
            stack_name: "aws-sam-cli-managed-default".into(),
            stack_id: "arn:aws:cloudformation:us-east-1:123456789012:stack/aws-sam-cli-managed-default/1".into(),
            stack_status: "CREATE_COMPLETE".into(),
            outputs: Some(vec![StackOutput {
                output_key: "SourceBucket".into(),
                output_value: Some("aws-sam-cli-managed-default-samclisourcebucket-1".into()),
                description: None,
            }]),
            tags: Some(vec![Tag {
                key: "ManagedStackSource".into(),
                value: "AwsSamCli".into(),
            }]),
            ..Stack::default()
        },
        None,
    ));
    let clients = DeployClients::new(Clients::s3_only(s3.clone()), cfn);
    let mut opts = a.opts();
    opts.s3_bucket = None;
    opts.resolve_s3 = true;
    let console = Console::capture([]);
    sam_deploy::deploy(&opts, &clients, &console).await.unwrap();
    assert!(console
        .stdout()
        .contains("\n\tManaged S3 bucket: aws-sam-cli-managed-default-samclisourcebucket-1\n"));
    assert_eq!(
        s3.keys("aws-sam-cli-managed-default-samclisourcebucket-1")
            .len(),
        2
    );

    opts.s3_bucket = Some("other".into());
    let err = sam_deploy::deploy(&opts, &clients, &console)
        .await
        .unwrap_err();
    assert_eq!(err, DeployError::DeployResolveS3AndS3Set);
    assert_real_app_dir_untouched(&real);
}

/// The managed-bucket bootstrap when the stack does not exist yet, replayed from a
/// recording authored from upstream's `test_managed_cloudformation_stack.py` mocks and the
/// CloudFormation API reference.
#[tokio::test(start_paused = true)]
async fn managed_stack_bootstrap_matches_recording() {
    let real = real_app_dir_state();
    let app_dir = tempfile::tempdir().unwrap();
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/managed-stack-create.json"
    );
    let cfn = ReplayCloudFormation::from_json(&std::fs::read_to_string(path).unwrap()).unwrap();
    let console = Console::capture([]);
    let bucket = sam_deploy::bootstrap::manage_stack(&cfn, &console, app_dir.path())
        .await
        .unwrap();
    cfn.finish().unwrap();
    assert_eq!(
        bucket,
        "aws-sam-cli-managed-default-samclisourcebucket-abcdefghijkl"
    );
    assert_eq!(
        console.stdout(),
        "\tCreating the required resources...\n\tSuccessfully created!\n"
    );
    assert_real_app_dir_untouched(&real);
}

#[tokio::test(start_paused = true)]
async fn managed_stack_sanity_checks() {
    let real = real_app_dir_state();
    let app_dir = tempfile::tempdir().unwrap();
    let stack = |tags: Option<Vec<Tag>>| {
        InMemoryCloudFormation::new().with_stack(
            Stack {
                stack_name: "aws-sam-cli-managed-default".into(),
                stack_status: "CREATE_COMPLETE".into(),
                outputs: Some(vec![]),
                tags,
                ..Stack::default()
            },
            None,
        )
    };
    let c = Console::capture([]);
    let e = sam_deploy::bootstrap::manage_stack(&stack(None), &c, app_dir.path())
        .await
        .unwrap_err();
    assert!(
        e.to_string()
            .contains("is missing Tags and/or Outputs information"),
        "{e}"
    );
    let wrong = Some(vec![Tag {
        key: "ManagedStackSource".into(),
        value: "Other".into(),
    }]);
    let e = sam_deploy::bootstrap::manage_stack(&stack(wrong), &c, app_dir.path())
        .await
        .unwrap_err();
    assert!(
        e.to_string().contains("ManagedStackSource tag shows Other"),
        "{e}"
    );
    let ok = Some(vec![Tag {
        key: "ManagedStackSource".into(),
        value: "AwsSamCli".into(),
    }]);
    let e = sam_deploy::bootstrap::manage_stack(&stack(ok), &c, app_dir.path())
        .await
        .unwrap_err();
    assert!(
        e.to_string()
            .contains("is missing the managed source bucket key"),
        "{e}"
    );
    assert_real_app_dir_untouched(&real);
}

#[tokio::test(start_paused = true)]
async fn managed_stack_is_created_in_the_simulator() {
    let real = real_app_dir_state();
    let app_dir = tempfile::tempdir().unwrap();
    let cfn = InMemoryCloudFormation::new();
    let c = Console::capture([]);
    let bucket = sam_deploy::bootstrap::manage_stack(&cfn, &c, app_dir.path())
        .await
        .unwrap();
    assert_eq!(bucket, "aws-sam-cli-managed-default-samclisourcebucket");
    let req = &cfn.calls()[1].1;
    assert_eq!(req["ChangeSetName"], "InitialCreation");
    assert_eq!(req["Capabilities"], json!(["CAPABILITY_IAM"]));
    assert_eq!(
        req["Tags"],
        json!([{"Key": "ManagedStackSource", "Value": "AwsSamCli"}])
    );
    assert_real_app_dir_untouched(&real);
}

#[tokio::test(start_paused = true)]
async fn delete_removes_stack_and_prefix_artifacts() {
    let a = app();
    sam_deploy::deploy(&a.opts(), &a.clients(), &Console::capture([]))
        .await
        .unwrap();
    a.s3.insert("bucket", "other-app/keep", b"x");
    assert_eq!(a.s3.keys("bucket").len(), 3);
    let clients = DeleteClients {
        cloudformation: a.cfn.clone(),
        s3: a.s3.clone(),
        ecr: Arc::new(InMemoryEcr::new()),
    };
    let opts = DeleteOptions {
        stack_name: "sam-app".into(),
        region: "us-east-1".into(),
        no_prompts: true,
        ..DeleteOptions::default()
    };
    let console = Console::capture([]);
    let out = sam_deploy::delete(&opts, &clients, &console).await.unwrap();
    assert_eq!(out, DeleteOutcome::Deleted);
    assert!(a.cfn.stack("sam-app").is_none());
    // Bucket and prefix were read back from the deployed template (get_s3_info).
    assert_eq!(a.s3.keys("bucket"), ["other-app/keep"]);
    let stdout = console.stdout();
    assert!(stdout.contains("\t- Deleting Cloudformation stack sam-app\n"));
    assert!(stdout.ends_with("\nDeleted successfully\n"));
    let err = console.stderr();
    assert!(
        err.contains("\t- Deleting S3 object with key sam-app/"),
        "{err}"
    );
}

#[tokio::test(start_paused = true)]
async fn delete_with_prompts_answered_no_keeps_the_stack() {
    let a = app();
    sam_deploy::deploy(&a.opts(), &a.clients(), &Console::capture([]))
        .await
        .unwrap();
    let clients = DeleteClients {
        cloudformation: a.cfn.clone(),
        s3: a.s3.clone(),
        ecr: Arc::new(InMemoryEcr::new()),
    };
    let opts = DeleteOptions {
        stack_name: "sam-app".into(),
        region: "us-east-1".into(),
        ..DeleteOptions::default()
    };
    let console = Console::capture([false]);
    assert_eq!(
        sam_deploy::delete(&opts, &clients, &console).await.unwrap(),
        DeleteOutcome::Declined
    );
    assert!(console.stdout().starts_with(
        "\tAre you sure you want to delete the stack sam-app in the region us-east-1 ?"
    ));
    assert!(a.cfn.stack("sam-app").is_some());

    // Yes to the stack, no to the folder, yes to the template file only.
    let console = Console::capture([true, false, true]);
    sam_deploy::delete(&opts, &clients, &console).await.unwrap();
    let keys = a.s3.keys("bucket");
    assert_eq!(
        keys.len(),
        0,
        "code zip deleted with the function, template file by request: {keys:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn delete_of_a_missing_or_protected_stack() {
    let cfn = Arc::new(InMemoryCloudFormation::new().with_stack(
        Stack {
            stack_name: "protected".into(),
            stack_status: "CREATE_COMPLETE".into(),
            enable_termination_protection: true,
            ..Stack::default()
        },
        Some("{}"),
    ));
    let clients = DeleteClients {
        cloudformation: cfn,
        s3: Arc::new(InMemoryS3::new("us-east-1")),
        ecr: Arc::new(InMemoryEcr::new()),
    };
    let mut opts = DeleteOptions {
        stack_name: "missing".into(),
        region: "us-west-2".into(),
        no_prompts: true,
        ..DeleteOptions::default()
    };
    let console = Console::capture([]);
    assert_eq!(
        sam_deploy::delete(&opts, &clients, &console).await.unwrap(),
        DeleteOutcome::NotFound
    );
    assert_eq!(
        console.stdout(),
        "Error: The input stack missing does not exist on Cloudformation in the region us-west-2\n"
    );
    opts.stack_name = "protected".into();
    let e = sam_deploy::delete(&opts, &clients, &console)
        .await
        .unwrap_err();
    assert_eq!(
        e.to_string(),
        "Stack protected cannot be deleted while TerminationProtection is enabled."
    );
}

#[tokio::test]
async fn package_writes_json_and_prints_the_hint() {
    let a = app();
    let out = a.dir.path().join("packaged.json");
    let opts = PackageOptions {
        template_file: "template.yaml".into(),
        s3_bucket: Some("bucket".into()),
        output_template_file: Some(paths::path_str(&out)),
        use_json: true,
        no_progressbar: true,
        cwd: Some(a.cwd()),
        metadata: Some([("k".to_string(), "v".to_string())].into_iter().collect()),
        kms_key_id: Some("alias/key".into()),
        ..PackageOptions::default()
    };
    let console = Console::capture([]);
    sam_deploy::package(&opts, &Clients::s3_only(a.s3.clone()), &console)
        .await
        .unwrap();
    let text = std::fs::read_to_string(&out).unwrap();
    assert!(
        text.starts_with("{\n    \"AWSTemplateFormatVersion\": \"2010-09-09\","),
        "{text}"
    );
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    let code = v["Resources"]["HelloWorldFunction"]["Properties"]["CodeUri"]
        .as_str()
        .unwrap();
    assert!(code.starts_with("s3://bucket/"));
    assert_eq!(
        v["Resources"]["HelloWorldFunction"]["Metadata"],
        json!({"SamResourceId": "HelloWorldFunction"})
    );
    assert!(console
        .stdout()
        .contains("\nSuccessfully packaged artifacts and wrote output template to file "));
    let put = a.s3.calls().into_iter().find_map(|c| match c {
        S3Call::Put(p) => Some(p),
        _ => None,
    });
    let put = put.unwrap();
    assert_eq!(put.server_side_encryption, "aws:kms");
    assert_eq!(put.sse_kms_key_id.as_deref(), Some("alias/key"));
    assert_eq!(put.metadata.unwrap()["k"], "v");

    // A second package is a cache hit: nothing uploaded, an info line instead.
    let console = Console::capture([]);
    let before = a.s3.calls().len();
    sam_deploy::package(&opts, &Clients::s3_only(a.s3.clone()), &console)
        .await
        .unwrap();
    assert!(!a.s3.calls()[before..]
        .iter()
        .any(|c| matches!(c, S3Call::Put(_))));
    assert!(console
        .stderr()
        .contains("File with same data already exists at "));
}

#[tokio::test]
async fn package_errors_name_the_resource() {
    let a = app();
    std::fs::write(
        a.dir.path().join("template.yaml"),
        "Resources:\n  F:\n    Type: AWS::Serverless::Function\n    Properties:\n      CodeUri: missing/\n",
    )
    .unwrap();
    let opts = PackageOptions {
        template_file: "template.yaml".into(),
        s3_bucket: Some("bucket".into()),
        cwd: Some(a.cwd()),
        ..PackageOptions::default()
    };
    let e = sam_deploy::package(
        &opts,
        &Clients::s3_only(a.s3.clone()),
        &Console::capture([]),
    )
    .await
    .unwrap_err();
    assert_eq!(
        e.to_string(),
        format!(
            "Unable to upload artifact missing/ referenced by CodeUri parameter of F resource.\nParameter CodeUri of resource F refers to a file or folder that does not exist {}/missing",
            a.cwd()
        )
    );
    let mut opts = opts;
    opts.s3_bucket = None;
    std::fs::write(
        a.dir.path().join("template.yaml"),
        "Resources:\n  F:\n    Type: AWS::Serverless::Function\n    Properties:\n      CodeUri: hello_world/\n",
    )
    .unwrap();
    let e = sam_deploy::package(
        &opts,
        &Clients::s3_only(a.s3.clone()),
        &Console::capture([]),
    )
    .await
    .unwrap_err();
    assert!(
        e.to_string()
            .contains("S3 Bucket not specified, use --s3-bucket"),
        "{e}"
    );
}
