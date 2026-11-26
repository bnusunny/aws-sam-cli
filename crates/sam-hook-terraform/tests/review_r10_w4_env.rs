//! Review r10/w4 F2: `_validate_environment_variables` against a `TF_CLI_ARGS` value that is
//! not valid UTF-8. Python's `os.environ` keeps such a value (surrogate-escaped), so
//! `-target` is still found and blocked; `std::env::var` returns `Err` for it, which the port
//! reads as "unset". One test function: it owns this binary's environment.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;

use sam_hook_terraform::{prepare_with, PrepareParams};

#[test]
#[ignore = "review-r10-w4 F2: a non-UTF-8 TF_CLI_ARGS skips the -target/-destroy check (fails on 06ffb3e)"]
fn non_utf8_tf_cli_args_is_still_checked() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let plan = root.join("plan.json");
    std::fs::write(&plan, r#"{"planned_values": {"root_module": {}}}"#).unwrap();
    std::env::set_var(
        "TF_CLI_ARGS",
        OsString::from_vec(b"-target=aws_lambda_function.f \xff".to_vec()),
    );
    let r = prepare_with(
        &PrepareParams {
            iac_project_path: root.to_path_buf(),
            output_dir_path: root.join(".aws-sam-iacs/iacs_metadata"),
            debug: true,
            profile: None,
            region: None,
            skip_prepare_infra: false,
            plan_file: Some(plan),
            project_root_dir: None,
            mount_symlinks: false,
        },
        Some("python3"),
    );
    std::env::remove_var("TF_CLI_ARGS");
    let e = r.expect_err("a blocked -target in TF_CLI_ARGS must stop prepare");
    assert_eq!(
        e.class_name(),
        "UnallowedEnvironmentVariableArgumentException"
    );
}
