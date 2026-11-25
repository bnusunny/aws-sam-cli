//! Parity with upstream's `Deployer` (change set create/wait/describe, execute, event
//! streaming, waiters, output table) on recorded CloudFormation exchanges.
//!
//! `tests/golden/deploy/<scenario>.json` was produced by `tests/oracle/deploy_oracle.py`:
//! upstream 1.174.1's `Deployer` and botocore's waiters run against a scripted client.
//! This test replays the same exchanges into the Rust `Deployer` through
//! `ReplayCloudFormation` and checks, exactly: every request (in order), the stdout
//! (tables and messages) and the final error message.

use std::path::Path;
use std::sync::Arc;

use serde_json::Value;

use sam_common::aws::cloudformation::{Parameter, Recording, ReplayCloudFormation, Tag};
use sam_deploy::deployer::{Deployer, FailureMode, FixedClock};
use sam_deploy::Console;

const STACK: &str = "sam-app";
const TEMPLATE: &str = "Resources:\n  Bucket:\n    Type: AWS::S3::Bucket\n";
/// 2024-05-06T07:08:09Z, the oracle's frozen clock.
const NOW: i64 = 1_714_979_289_000_000;

async fn run(name: &str) {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/golden/deploy/{name}.json"));
    let golden: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let recording: Recording = serde_json::from_value(golden.clone()).unwrap();
    let args = &golden["args"];
    let params: Vec<Parameter> = serde_json::from_value(args["params"].clone()).unwrap();
    let caps: Option<Vec<String>> = serde_json::from_value(args["capabilities"].clone()).unwrap();
    let tags: Vec<Tag> = serde_json::from_value(args["tags"].clone()).unwrap();

    let cfn = Arc::new(ReplayCloudFormation::new(recording));
    let console = Console::capture([]);
    let mut d = Deployer::new(cfn.clone(), console.clone());
    d.client_sleep = 5.0;
    d.clock = Arc::new(FixedClock(NOW));

    let result: sam_deploy::Result<()> = async {
        let cs = d
            .create_and_wait_for_changeset(
                STACK,
                TEMPLATE,
                &params,
                caps.as_deref(),
                None,
                None,
                None,
                &tags,
                None,
            )
            .await?;
        if args["execute"].as_bool().unwrap() {
            let marker = d.get_last_event_time(STACK, 0).await;
            d.execute_changeset(&cs.id, STACK, false, false).await?;
            d.wait_for_execute(
                STACK,
                &cs.changeset_type,
                false,
                FailureMode::Rollback,
                marker,
                60,
            )
            .await?;
        }
        Ok(())
    }
    .await;

    cfn.finish()
        .unwrap_or_else(|e| panic!("{name}: requests differ from the recording:\n{e}"));
    let want_stdout = golden["stdout"].as_str().unwrap();
    let got_stdout = console.stdout();
    if want_stdout != got_stdout {
        for (i, (w, g)) in want_stdout.lines().zip(got_stdout.lines()).enumerate() {
            assert_eq!(w, g, "{name}: stdout line {}", i + 1);
        }
        assert_eq!(want_stdout, got_stdout, "{name}: stdout");
    }
    let want_err = golden["error"].as_str();
    assert_eq!(
        result.err().map(|e| e.to_string()).as_deref(),
        want_err,
        "{name}: error"
    );
}

#[tokio::test(start_paused = true)]
async fn create_stack_change_set_events_and_outputs() {
    run("create").await;
}

#[tokio::test(start_paused = true)]
async fn empty_update_change_set() {
    run("empty-update").await;
}

#[tokio::test(start_paused = true)]
async fn failed_create_reports_waiter_error() {
    run("create-fails").await;
}
