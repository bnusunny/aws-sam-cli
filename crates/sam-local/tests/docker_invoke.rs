//! End-to-end checks against a real Docker daemon: loopback-only port publishing, warm
//! container reuse and cleanup, timeout, region and OOM behaviour. Skip/fail rules: see
//! `common/mod.rs` (dev mode SKIPs with a message, CI mode fails).

mod common;

use bollard::query_parameters::InspectContainerOptions;
use common::{app, app_with, lambda_containers, ready};
use sam_local::{LocalInvokeOptions, LocalLambdaRunner, WarmContainers};

#[tokio::test]
async fn warm_containers_publish_on_loopback_and_are_cleaned_up() {
    let Some(rie) = ready().await else { return };
    let tmp = tempfile::tempdir().unwrap();
    let t = app(
        tmp.path(),
        "WarmFn",
        "import os\ndef handler(event, context):\n    return {'pid': os.getpid(), 'in': event}\n",
        10,
    );
    let docker = bollard::Docker::connect_with_local_defaults().unwrap();
    let before = lambda_containers(&docker, "WarmFn").await;
    let mut runner = LocalLambdaRunner::new(LocalInvokeOptions {
        template_file: t,
        skip_pull_image: true,
        rie_dir: rie,
        warm_containers: Some(WarmContainers::Eager),
        ..Default::default()
    })
    .await
    .unwrap();
    let ids: Vec<String> = lambda_containers(&docker, "WarmFn")
        .await
        .into_iter()
        .filter(|i| !before.contains(i))
        .collect();
    assert_eq!(ids.len(), 1, "eager mode starts exactly one container");
    let info = docker
        .inspect_container(&ids[0], None::<InspectContainerOptions>)
        .await
        .unwrap();
    // RIE's port is Docker's choice: requested with no host port, then read back.
    let published = sam_local::docker::published_port(&info, 8080).expect("8080 published");
    assert_ne!(published, 0);
    let bindings = info.host_config.unwrap().port_bindings.unwrap();
    let rie = &bindings["8080/tcp"].as_ref().unwrap()[0];
    assert_eq!(
        rie.host_port.as_deref(),
        Some(""),
        "a fixed RIE host port was requested"
    );
    for (port, b) in &bindings {
        for pb in b.as_ref().unwrap() {
            assert_eq!(
                pb.host_ip.as_deref(),
                Some("127.0.0.1"),
                "{port} published off-loopback"
            );
        }
    }
    assert!(bindings.contains_key("8080/tcp"));

    let a = runner.invoke("WarmFn", r#"{"n": 1}"#).await.unwrap();
    let b = runner.invoke("WarmFn", r#"{"n": 2}"#).await.unwrap();
    let pa: serde_json::Value = serde_json::from_slice(&a.stdout).unwrap();
    let pb: serde_json::Value = serde_json::from_slice(&b.stdout).unwrap();
    assert_eq!(pa["in"]["n"], 1);
    assert_eq!(pb["in"]["n"], 2);
    assert_eq!(pa["pid"], pb["pid"], "warm container reused across invokes");

    runner.shutdown().await;
    let after = lambda_containers(&docker, "WarmFn").await;
    assert!(
        !after.contains(&ids[0]),
        "warm container removed on shutdown"
    );
}

#[tokio::test]
async fn cold_invoke_times_out_and_cleans_up() {
    let Some(rie) = ready().await else { return };
    let tmp = tempfile::tempdir().unwrap();
    let t = app(
        tmp.path(),
        "ColdFn",
        "import time\ndef handler(event, context):\n    time.sleep(30)\n    return 'late'\n",
        1,
    );
    let docker = bollard::Docker::connect_with_local_defaults().unwrap();
    let before = lambda_containers(&docker, "ColdFn").await;
    let out = sam_local::local_invoke(LocalInvokeOptions {
        template_file: t,
        skip_pull_image: true,
        rie_dir: rie,
        ..Default::default()
    })
    .await
    .unwrap();
    assert!(out.timed_out);
    assert!(out.stdout.is_empty());
    let leaked: Vec<String> = lambda_containers(&docker, "ColdFn")
        .await
        .into_iter()
        .filter(|i| !before.contains(i))
        .collect();
    assert!(leaked.is_empty(), "cold container removed: {leaked:?}");
}

#[tokio::test]
async fn non_loopback_interface_is_refused() {
    common::isolate_aws_env();
    let tmp = tempfile::tempdir().unwrap();
    let t = app(
        tmp.path(),
        "RefusedFn",
        "def handler(e, c):\n    return 1\n",
        3,
    );
    let err = LocalLambdaRunner::new(LocalInvokeOptions {
        template_file: t,
        container_host_interface: "0.0.0.0".into(),
        ..Default::default()
    })
    .await
    .err()
    .expect("0.0.0.0 must be refused");
    assert!(err.to_string().contains("not a loopback address"), "{err}");
}

const ENV_ECHO: &str = "import os\ndef handler(event, context):\n    return {k: os.environ.get(k) for k in ('AWS_REGION', 'AWS_DEFAULT_REGION', 'R')}\n";

/// F2: `--region` reaches the container like upstream's boto session region (and the
/// resolver's `AWS::Region`).
#[tokio::test]
async fn region_reaches_the_container_env() {
    let Some(rie) = ready().await else { return };
    let tmp = tempfile::tempdir().unwrap();
    let t = app_with(
        tmp.path(),
        "RegionFn",
        ENV_ECHO,
        "      Environment:\n        Variables:\n          R: !Ref AWS::Region\n",
    );
    let out = sam_local::local_invoke(LocalInvokeOptions {
        template_file: t,
        region: Some("ap-south-1".into()),
        shell_env: Some(Default::default()),
        skip_pull_image: true,
        rie_dir: rie.clone(),
        ..Default::default()
    })
    .await
    .unwrap();
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        r#"{"AWS_REGION": "ap-south-1", "AWS_DEFAULT_REGION": "ap-south-1", "R": "ap-south-1"}"#
    );

    // No --region: the profile's region from the AWS config file, as boto's session.
    let cfg = tmp.path().join("aws-config");
    std::fs::write(
        &cfg,
        "[default]\nregion = us-west-2\n[profile dev]\nregion = eu-west-3\n",
    )
    .unwrap();
    let out = sam_local::local_invoke(LocalInvokeOptions {
        template_file: tmp.path().join("template.yaml"),
        profile: Some("dev".into()),
        shell_env: Some([("AWS_CONFIG_FILE".to_string(), cfg.display().to_string())].into()),
        skip_pull_image: true,
        rie_dir: rie,
        ..Default::default()
    })
    .await
    .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["AWS_REGION"], "eu-west-3");
    assert_eq!(v["AWS_DEFAULT_REGION"], "eu-west-3");
}

/// F5: upstream writes RIE's body to stdout, then fails with `ContainerFailureError`.
#[tokio::test]
async fn oom_returns_the_body_with_the_error() {
    let Some(rie) = ready().await else { return };
    let tmp = tempfile::tempdir().unwrap();
    let t = app_with(
        tmp.path(),
        "OomFn",
        "def handler(event, context):\n    b = b'x' * (900 * 1024 * 1024)\n    return len(b)\n",
        "      MemorySize: 128\n      Timeout: 20\n",
    );
    let docker = bollard::Docker::connect_with_local_defaults().unwrap();
    let before = lambda_containers(&docker, "OomFn").await;
    let err = sam_local::local_invoke(LocalInvokeOptions {
        template_file: t,
        skip_pull_image: true,
        rie_dir: rie,
        ..Default::default()
    })
    .await
    .expect_err("OOM must fail the invoke");
    assert_eq!(
        err.to_string(),
        "Container invocation failed due to maximum memory usage"
    );
    let sam_local::LocalError::OutOfMemory { stdout } = &err else {
        panic!("not OutOfMemory: {err:?}")
    };
    let body: serde_json::Value = serde_json::from_slice(stdout).unwrap();
    assert_eq!(body["errorType"], "Runtime.ExitError", "{body}");
    let leaked: Vec<String> = lambda_containers(&docker, "OomFn")
        .await
        .into_iter()
        .filter(|i| !before.contains(i))
        .collect();
    assert!(leaked.is_empty(), "OOM container removed: {leaked:?}");
}

/// r16 fix pass: `lambda_containers` lists only this process's containers. Another process's
/// container with the same function label (the same test in another worktree's gate on the
/// shared daemon) is not this test's. The containers are only created, never started.
#[tokio::test]
async fn lambda_containers_lists_only_this_processes_containers() {
    if ready().await.is_none() {
        return;
    }
    let docker = bollard::Docker::connect_with_local_defaults().unwrap();
    let me = std::process::id();
    let other = {
        let mut c = std::process::Command::new("true").spawn().unwrap();
        let pid = c.id();
        c.wait().unwrap();
        pid
    };
    let label = format!("IsoFn{me}");
    let mine = format!("sam-rs-{me}-iso-{me}");
    let theirs = format!("sam-rs-{other}-iso-{me}");
    for n in [&mine, &theirs] {
        let ok = std::process::Command::new("docker")
            .args(["create", "--pull", "never", "--name", n])
            .args(["--label", &format!("sam.cli.function.name={label}")])
            .args([common::BASE_IMAGE, "true"])
            .stdout(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "docker create {n}");
    }
    let listed = lambda_containers(&docker, &label).await;
    let id = |n: &str| {
        std::process::Command::new("docker")
            .args(["inspect", "--format", "{{.Id}}", n])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .unwrap_or_default()
    };
    let (mine_id, theirs_id) = (id(&mine), id(&theirs));
    for n in [&mine, &theirs] {
        let _ = std::process::Command::new("docker")
            .args(["rm", "-f", "-v", n])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    assert_eq!(listed, [mine_id], "another process's {theirs_id} listed");
}
