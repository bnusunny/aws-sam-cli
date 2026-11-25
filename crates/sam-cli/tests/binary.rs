//! The `sam` binary: exit codes and output shapes.

use std::path::Path;
use std::process::{Command, Output};

fn sam(args: &[&str], dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sam"))
        .args(args)
        .current_dir(dir)
        .env_remove("SAM_DEBUG")
        .output()
        .unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn version_and_info() {
    let d = tempfile::tempdir().unwrap();
    let out = sam(&["--version"], d.path());
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("SAM CLI, version {}\n", env!("CARGO_PKG_VERSION"))
    );
    let out = sam(&["--info"], d.path());
    assert!(out.status.success());
    let info: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    for k in [
        "version",
        "system",
        "additional_dependencies",
        "available_beta_feature_env_vars",
    ] {
        assert!(info.get(k).is_some(), "{k}");
    }
}

#[test]
fn groups_without_subcommand_print_help_and_exit_0() {
    let d = tempfile::tempdir().unwrap();
    for args in [&[][..], &["local"], &["remote", "test-event"]] {
        let out = sam(args, d.path());
        assert_eq!(out.status.code(), Some(0), "{args:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("Usage: sam"),
            "{args:?}"
        );
    }
}

#[test]
fn unported_commands_exit_2_with_not_implemented() {
    let d = tempfile::tempdir().unwrap();
    for args in [
        &["build"][..],
        &["local", "invoke", "Fn"],
        &["local", "generate-event", "s3", "put"],
        &["docs"],
    ] {
        let out = sam(args, d.path());
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(stderr(&out).contains("not yet implemented"), "{args:?}");
    }
}

#[test]
fn usage_errors_exit_2() {
    let d = tempfile::tempdir().unwrap();
    assert_eq!(
        sam(&["build", "--port", "1"], d.path()).status.code(),
        Some(2)
    );
    let out = sam(&["sync"], d.path());
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("Missing option '--stack-name'."));
    assert_eq!(
        sam(&["help"], d.path()).status.code(),
        Some(2),
        "no clap `help` subcommand"
    );
    // samcli option-class checks print click's bare `Error: <msg>` (no usage block).
    let out = sam(&["build", "--mount-with", "write"], d.path());
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        stderr(&out),
        "Error: Missing required parameter, need the --use-container flag in order to use --mount-with flag.\n"
    );
}

#[test]
fn config_errors_exit_1() {
    let d = tempfile::tempdir().unwrap();
    let out = sam(&["deploy", "--config-file", "nope.toml"], d.path());
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("Config file nope.toml does not exist or could not be read!"));
}

#[test]
fn save_params_writes_before_the_command_runs() {
    let d = tempfile::tempdir().unwrap();
    let out = sam(
        &[
            "build",
            "--save-params",
            "--cached",
            "--region",
            "eu-central-1",
        ],
        d.path(),
    );
    assert_eq!(out.status.code(), Some(2), "build itself is not ported yet");
    let text = std::fs::read_to_string(d.path().join("samconfig.toml")).unwrap();
    assert!(
        text.contains("[default.build.parameters]\ncached = true"),
        "{text}"
    );
    assert!(
        text.contains("[default.global.parameters]\nregion = \"eu-central-1\""),
        "{text}"
    );
}
