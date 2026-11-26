//! `_generate_plan_file` against a fake `terraform` on PATH (no real terraform is run).
//! One test function: it owns this test binary's PATH.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use sam_hook_terraform::{prepare_with, PrepareError, PrepareParams};

const PLAN: &str = r#"{"planned_values": {"root_module": {"resources": [{"address": "aws_lambda_function.f", "mode": "managed", "type": "aws_lambda_function", "name": "f", "provider_name": "registry.terraform.io/hashicorp/aws", "values": {"function_name": "f", "filename": "f.zip"}}]}}, "configuration": {"root_module": {"resources": [{"address": "aws_lambda_function.f", "mode": "managed", "type": "aws_lambda_function", "name": "f", "expressions": {"filename": {"constant_value": "f.zip"}}}]}}}"#;

fn fake_terraform(bin: &Path, script: &str) {
    let path = bin.join("terraform");
    std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn params(root: &Path) -> PrepareParams {
    PrepareParams {
        iac_project_path: root.to_path_buf(),
        output_dir_path: root.join(".aws-sam-iacs/iacs_metadata"),
        debug: true,
        profile: None,
        region: None,
        skip_prepare_infra: false,
        plan_file: None,
        project_root_dir: None,
        mount_symlinks: false,
    }
}

#[test]
fn terraform_subprocess_flows() {
    let bin = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let old_path = std::env::var("PATH").unwrap_or_default();
    // SAFETY-free in edition 2021; this binary has a single test, so nothing reads PATH
    // concurrently.
    std::env::set_var("PATH", format!("{}:{old_path}", bin.path().display()));
    let root = project.path();
    let plan_json = root.join("plan.out.json");
    std::fs::write(&plan_json, PLAN).unwrap();

    // success: init, plan -out <tmp>, show -json <tmp>, all in the project directory
    let log = root.join("calls.log");
    fake_terraform(
        bin.path(),
        &format!(
            "echo \"$(pwd -P) $*\" >> '{}'\ncase \"$1\" in show) cat '{}';; plan) test -f \"$3\" || exit 9;; esac",
            log.display(),
            plan_json.display()
        ),
    );
    let path = prepare_with(&params(root), Some("python3")).unwrap();
    let template = std::fs::read_to_string(path).unwrap();
    assert!(template.contains(&format!("\"Code\": \"{}/f.zip\"", root.display())));
    let calls = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = calls.lines().collect();
    assert_eq!(lines.len(), 3, "{calls}");
    let cwd = root.canonicalize().unwrap().display().to_string();
    assert_eq!(lines[0], format!("{cwd} init -input=false"));
    assert!(lines[1].starts_with(&format!("{cwd} plan -out ")));
    assert!(lines[1].ends_with(" -input=false"));
    let tmp = lines[1].split(' ').nth(3).unwrap();
    assert_eq!(lines[2], format!("{cwd} show -json {tmp}"));
    assert!(!Path::new(tmp).exists(), "plan temp file is removed");

    // init fails: PrepareHookException with the LoadingPatternError text
    fake_terraform(bin.path(), "echo 'Error: bad' >&2\nexit 1");
    let err = prepare_with(&params(root), Some("python3")).unwrap_err();
    assert_eq!(
        err,
        PrepareError::Prepare(
            "Error occurred when invoking a process:\nFailed to execute the subprocess. The process \
             ['terraform', 'init', '-input=false'] returned a non-zero exit code 1.\nError: bad\n"
                .into()
        )
    );

    // Terraform Cloud cannot save plans
    fake_terraform(
        bin.path(),
        "[ \"$1\" = plan ] && { echo 'Error: Terraform Cloud does not support saving the generated execution plan' >&2; exit 1; }\nexit 0",
    );
    let err = prepare_with(&params(root), Some("python3")).unwrap_err();
    assert!(matches!(err, PrepareError::TerraformCloud(_)));
    assert!(err
        .to_string()
        .starts_with("Terraform Cloud does not currently support generating local plan files"));

    // show fails: CalledProcessError path
    fake_terraform(
        bin.path(),
        "[ \"$1\" = show ] && { echo 'show failed' >&2; exit 2; }\nexit 0",
    );
    let err = prepare_with(&params(root), Some("python3")).unwrap_err();
    assert_eq!(
        err,
        PrepareError::Prepare(
            "There was an error while preparing the Terraform application.\nshow failed\n".into()
        )
    );

    // no terraform on PATH
    std::env::set_var("PATH", project.path().join("empty").display().to_string());
    let err = prepare_with(&params(root), Some("python3")).unwrap_err();
    assert_eq!(
        err.to_string(),
        "Error occurred when invoking a process:\nFailed to execute the subprocess. Subprocess execution \
         failed ['terraform', 'init', '-input=false']. [Errno 2] No such file or directory: 'terraform'"
    );
    std::env::set_var("PATH", old_path);
}
