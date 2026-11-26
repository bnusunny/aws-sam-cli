//! F1: SIGINT (Ctrl-C) or SIGTERM during an invoke stops and removes the container, as
//! upstream's `except KeyboardInterrupt` + `finally: _on_invoke_done` does. The signal goes to
//! this test process, so this file is its own test binary with a single test.

#![cfg(unix)]

mod common;

use std::time::Duration;

use common::{app, lambda_containers, ready};
use sam_local::LocalInvokeOptions;

#[tokio::test]
async fn signal_during_invoke_removes_the_container() {
    let Some(rie) = ready().await else { return };
    let docker = bollard::Docker::connect_with_local_defaults().unwrap();
    for sig in ["INT", "TERM"] {
        let tmp = tempfile::tempdir().unwrap();
        let name = format!("Hang{sig}");
        let t = app(
            tmp.path(),
            &name,
            "import time\ndef handler(event, context):\n    time.sleep(25)\n    return 'late'\n",
            30,
        );
        let before = lambda_containers(&docker, &name).await;
        let invoke = tokio::spawn(sam_local::local_invoke(LocalInvokeOptions {
            template_file: t,
            skip_pull_image: true,
            rie_dir: Some(rie.clone()),
            ..Default::default()
        }));
        // Wait until the function is running in its container. Up to 60 s: when the rapid
        // overlay image has to be (re)built first (e.g. right after the M4 harness ran with
        // --force-image-build), the container appears only after that build.
        let mut started = None;
        for _ in 0..600 {
            let new: Vec<String> = lambda_containers(&docker, &name)
                .await
                .into_iter()
                .filter(|i| !before.contains(i))
                .collect();
            if let Some(id) = new.first() {
                started = Some(id.clone());
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let Some(id) = started else {
            if invoke.is_finished() {
                panic!(
                    "container never appeared; invoke returned {:?}",
                    invoke.await
                );
            }
            panic!("container never appeared (invoke still running)");
        };
        tokio::time::sleep(Duration::from_secs(2)).await;
        let status = std::process::Command::new("kill")
            .args([format!("-{sig}"), std::process::id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        let out = tokio::time::timeout(Duration::from_secs(15), invoke)
            .await
            .unwrap_or_else(|_| panic!("SIG{sig}: invoke did not stop"))
            .unwrap()
            .unwrap();
        assert!(out.interrupted, "SIG{sig}: not reported as interrupted");
        assert!(out.stdout.is_empty(), "SIG{sig}: {:?}", out.stdout);
        let left = lambda_containers(&docker, &name).await;
        assert!(!left.contains(&id), "SIG{sig}: container {id} left behind");
    }
}
