//! `tests/unit/hook_packages/terraform/hooks/prepare/test_hook.py` (the parts that do not
//! run terraform; see `tests/terraform_cli.rs` for those).

use super::*;

fn params(root: &Path) -> PrepareParams {
    PrepareParams {
        iac_project_path: root.to_path_buf(),
        output_dir_path: root.join(".aws-sam-iacs/iacs_metadata"),
        debug: false,
        profile: None,
        region: None,
        skip_prepare_infra: false,
        plan_file: None,
        project_root_dir: None,
        mount_symlinks: false,
    }
}

// test_validate_environment_variables*
#[test]
fn blocked_tf_cli_args() {
    for (var, value, blocked) in [
        ("TF_CLI_ARGS", "-target=aws_lambda_function.f", true),
        ("TF_CLI_ARGS_plan", "-input=false -destroy", true),
        ("TF_CLI_ARGS_apply", "  -target", true),
        ("TF_CLI_ARGS", "-var=target=1 -targets", false),
        ("TF_CLI_ARGS", "", false),
    ] {
        let r = validate_environment_variables_with(|k| (k == var).then(|| value.to_string()));
        match (r, blocked) {
            (Err(e), true) => assert_eq!(
                e.to_string(),
                format!(
                    "Environment variable '{var}' contains a blocked argument, please validate it does not \
                     contain: ['-target', '-destroy']"
                )
            ),
            (Ok(()), false) => {}
            (r, _) => panic!("{var}={value}: {r:?}"),
        }
    }
}

// test_prepare_with_no_output_dir_path
#[test]
fn missing_output_dir() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = params(dir.path());
    p.output_dir_path = PathBuf::new();
    assert_eq!(
        prepare(&p).unwrap_err(),
        PrepareError::Prepare("OutputDirPath was not supplied".into())
    );
}

// test_skip_prepare_infra_with_metadata_file
#[test]
fn skip_prepare_infra_with_existing_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = params(dir.path());
    p.skip_prepare_infra = true;
    let out = dir.path().join(".aws-sam-iacs/iacs_metadata");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("template.json"), "{}").unwrap();
    // terraform would be needed otherwise; the existing file is returned untouched
    assert_eq!(prepare(&p).unwrap(), out.join("template.json"));
    assert_eq!(
        std::fs::read_to_string(out.join("template.json")).unwrap(),
        "{}"
    );
}

#[test]
fn relative_output_dir_and_plan_file_errors() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = params(dir.path());
    p.output_dir_path = PathBuf::from("out/./meta");
    let plan = dir.path().join("plan.json");
    std::fs::write(&plan, r#"{"planned_values": {}}"#).unwrap();
    p.plan_file = Some(plan);
    let path = prepare(&p).unwrap();
    assert_eq!(path, dir.path().join("out/meta/template.json"));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        r#"{"AWSTemplateFormatVersion": "2010-09-09", "Resources": {}, "Metadata": {"AWS::SAM::Hook": {"HookName": "terraform"}}}"#
    );

    p.plan_file = Some(dir.path().join("missing.json"));
    assert_eq!(
        prepare(&p).unwrap_err().to_string(),
        format!(
            "OSError: [Errno 2] No such file or directory: '{}'",
            dir.path().join("missing.json").display()
        )
    );
}

// test_update_resources_paths
#[test]
fn update_resources_paths_makes_code_absolute() {
    let mut resources = serde_json::json!({
        "Func": {"Type": "AWS::Lambda::Function", "Properties": {"Code": "./src/f.zip"}},
        "Abs": {"Type": "AWS::Lambda::Function", "Properties": {"Code": "/abs/f.zip"}},
        "S3": {"Type": "AWS::Lambda::Function", "Properties": {"Code": {"S3Bucket": "b"}}},
        "Layer": {"Type": "AWS::Lambda::LayerVersion", "Properties": {"Content": "layer//l.zip"}},
        "Other": {"Type": "AWS::S3::Bucket", "Properties": {"Code": "x"}},
    });
    update_resources_paths(resources.as_object_mut().unwrap(), "/app/root");
    assert_eq!(
        resources["Func"]["Properties"]["Code"],
        "/app/root/src/f.zip"
    );
    assert_eq!(resources["Abs"]["Properties"]["Code"], "/abs/f.zip");
    assert_eq!(resources["S3"]["Properties"]["Code"]["S3Bucket"], "b");
    assert_eq!(
        resources["Layer"]["Properties"]["Content"],
        "/app/root/layer/l.zip"
    );
    assert_eq!(resources["Other"]["Properties"]["Code"], "x");
}

#[test]
fn tf_cloud_help_message_text() {
    assert_eq!(
        tf_cloud_help_message(),
        "Terraform Cloud does not currently support generating local plan files that AWS SAM CLI uses to \
         parse the Terraform project.\nTo use AWS SAM CLI with Terraform Cloud applications, provide a plan \
         file using the --terraform-plan-file flag.\n\nFor more information, follow the link: \
         https://docs.aws.amazon.com/serverless-application-model/latest/developerguide/gs-terraform-support.html\
         #gs-terraform-support-cloud"
    );
}
