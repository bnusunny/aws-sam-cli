//! Shared setup for the tests that need a real Docker daemon.
//!
//! Dev mode: when Docker, the python3.13 base image or upstream's RIE binary is missing, the
//! test prints `SKIP: ...` (straight to stderr, so it shows without `--nocapture`) and passes.
//! CI mode (`CI` set to anything but `""`/`0`/`false`, `SAM_RS_STRICT=1` as `make
//! check-strict` sets, or `SAM_RS_REQUIRE_DOCKER=1`): the same conditions FAIL the test, and
//! `SAM_RS_RIE_DIR`, when set, must hold the RIE; unset, the embedded copy (`bundled-rie`) is
//! used, and without that feature CI mode requires it (no layout guessing).

#![allow(dead_code)] // each test binary uses a different subset

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use bollard::query_parameters::ListContainersOptions;

pub const BASE_IMAGE: &str = "public.ecr.aws/lambda/python:3.13-x86_64";

pub fn ci_mode() -> bool {
    let set = |k: &str| {
        std::env::var(k)
            .is_ok_and(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "" | "0" | "false"))
    };
    set("CI") || set("SAM_RS_STRICT") || set("SAM_RS_REQUIRE_DOCKER")
}

/// `Some(dir)`: `$SAM_RS_RIE_DIR` (or, without the `bundled-rie` feature in dev mode, the
/// upstream clone); `None`: the embedded copy.
fn rie_dir(ci: bool) -> Result<Option<PathBuf>, String> {
    let ok = |d: &Path| d.join("aws-lambda-rie-x86_64").is_file();
    if let Some(d) = std::env::var_os("SAM_RS_RIE_DIR").map(PathBuf::from) {
        return if ok(&d) {
            Ok(Some(d))
        } else {
            Err(format!(
                "SAM_RS_RIE_DIR={} has no aws-lambda-rie-x86_64",
                d.display()
            ))
        };
    }
    if sam_local::docker::BUNDLED_RIE {
        return Ok(None);
    }
    if ci {
        return Err("SAM_RS_RIE_DIR is not set (required in CI mode without bundled-rie)".into());
    }
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    ["../../../upstream", "../../../../upstream"]
        .iter()
        .map(|u| here.join(u).join("aws-sam-cli/samcli/local/rapid"))
        .find(|d| ok(d))
        .map(Some)
        .ok_or_else(|| "upstream RIE binaries not found (set SAM_RS_RIE_DIR)".into())
}

async fn check() -> Result<Option<PathBuf>, String> {
    let rie = rie_dir(ci_mode())?;
    let d =
        bollard::Docker::connect_with_local_defaults().map_err(|e| format!("no Docker: {e}"))?;
    d.ping()
        .await
        .map_err(|e| format!("Docker unreachable: {e}"))?;
    d.inspect_image(BASE_IMAGE)
        .await
        .map_err(|_| format!("{BASE_IMAGE} not pulled"))?;
    Ok(rie)
}

/// Never reach a real AWS account from these tests: dummy credentials, no IMDS, no AWS config
/// or credentials file, no profile, whatever the shell that started `cargo test` had. Tests
/// that pass no `shell_env` read this process's environment (region lookup included).
pub fn isolate_aws_env() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        for k in [
            "AWS_PROFILE",
            "AWS_DEFAULT_PROFILE",
            "AWS_SESSION_TOKEN",
            "AWS_SECURITY_TOKEN",
            "AWS_ROLE_ARN",
            "AWS_WEB_IDENTITY_TOKEN_FILE",
            "AWS_CONTAINER_CREDENTIALS_FULL_URI",
            "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
        ] {
            std::env::remove_var(k);
        }
        for (k, v) in [
            ("AWS_ACCESS_KEY_ID", "testing"),
            ("AWS_SECRET_ACCESS_KEY", "testing"),
            ("AWS_EC2_METADATA_DISABLED", "true"),
            ("AWS_CONFIG_FILE", "/dev/null"),
            ("AWS_SHARED_CREDENTIALS_FILE", "/dev/null"),
        ] {
            std::env::set_var(k, v);
        }
        // The app dir (the layer cache) never resolves to the real
        // ~/.aws-sam: one under cargo's per-target temp dir, reused across runs (`cargo clean`
        // removes it).
        let app = Path::new(env!("CARGO_TARGET_TMPDIR")).join("sam-local-app-dir");
        std::env::set_var("__SAM_CLI_APP_DIR", app);
    });
}

/// The RIE directory (`None` inside: the embedded copy) when the Docker tests can run;
/// `None` = skip (dev mode only).
pub async fn ready() -> Option<Option<PathBuf>> {
    isolate_aws_env();
    match check().await {
        Ok(rie) => Some(rie),
        Err(why) if ci_mode() => panic!("Docker test cannot run in CI mode: {why}"),
        Err(why) => {
            let _ = writeln!(std::io::stderr(), "SKIP (dev mode): {why}");
            None
        }
    }
}

pub fn app(dir: &Path, name: &str, handler_src: &str, timeout: u32) -> PathBuf {
    app_with(
        dir,
        name,
        handler_src,
        &format!("      Timeout: {timeout}\n"),
    )
}

/// A one-function python3.13 app; `extra` is appended to the function's Properties.
pub fn app_with(dir: &Path, name: &str, handler_src: &str, extra: &str) -> PathBuf {
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/app.py"), handler_src).unwrap();
    let t = dir.join("template.yaml");
    std::fs::write(
        &t,
        format!(
            "Transform: AWS::Serverless-2016-10-31\nResources:\n  {name}:\n    Type: AWS::Serverless::Function\n    Properties:\n      CodeUri: src\n      Handler: app.handler\n      Runtime: python3.13\n{extra}"
        ),
    )
    .unwrap();
    t
}

/// Ids of the containers (running or not) labelled with this function name that this test
/// process created (sam-local names every container `sam-rs-<pid>-...`). r16 fix pass: the
/// label alone matched the same test's containers in another process on the shared daemon
/// (another worktree's gate), which read as a leak or as this test's own container.
pub async fn lambda_containers(d: &bollard::Docker, fn_name: &str) -> Vec<String> {
    let filters = HashMap::from([
        (
            "label".to_string(),
            vec![format!("sam.cli.function.name={fn_name}")],
        ),
        (
            "name".to_string(),
            vec![format!("^/sam-rs-{}-", std::process::id())],
        ),
    ]);
    d.list_containers(Some(ListContainersOptions {
        all: true,
        filters: Some(filters),
        ..Default::default()
    }))
    .await
    .unwrap()
    .into_iter()
    .filter_map(|c| c.id)
    .collect()
}
