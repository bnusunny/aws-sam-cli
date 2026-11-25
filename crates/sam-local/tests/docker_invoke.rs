//! End-to-end checks against a real Docker daemon: loopback-only port publishing, warm
//! container reuse and cleanup, timeout, region and OOM behaviour. Skip/fail rules: see
//! `common/mod.rs` (dev mode SKIPs with a message, CI mode fails).

mod common;

use bollard::query_parameters::InspectContainerOptions;
use common::{app, lambda_containers, ready};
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
        rie_dir: Some(rie),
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
    let bindings = info.host_config.unwrap().port_bindings.unwrap();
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
        rie_dir: Some(rie),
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
