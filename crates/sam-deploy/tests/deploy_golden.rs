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
use sam_common::console::Console;
use sam_deploy::deployer::{Deployer, FailureMode, FixedClock, OutputMode};

const STACK: &str = "sam-app";
const TEMPLATE: &str = "Resources:\n  Bucket:\n    Type: AWS::S3::Bucket\n";
/// 2024-05-06T07:08:09Z, the oracle's frozen clock.
const NOW: i64 = 1_714_979_289_000_000;

/// Replays `<name>.json` into the Rust `Deployer`, checks the requests, and returns the
/// golden, the Rust stdout and the Rust error.
async fn replay(name: &str) -> (Value, String, Option<String>) {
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
    if args["output"].as_str() == Some("json") {
        d.output_mode = OutputMode::Json;
    }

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
    (
        golden,
        console.stdout(),
        result.err().map(|e| e.to_string()),
    )
}

async fn run(name: &str) {
    let (golden, got_stdout, got_err) = replay(name).await;
    let want_stdout = golden["stdout"].as_str().unwrap();
    if want_stdout != got_stdout {
        for (i, (w, g)) in want_stdout.lines().zip(got_stdout.lines()).enumerate() {
            assert_eq!(w, g, "{name}: stdout line {}", i + 1);
        }
        assert_eq!(want_stdout, got_stdout, "{name}: stdout");
    }
    assert_eq!(
        got_err.as_deref(),
        golden["error"].as_str(),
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

#[tokio::test(start_paused = true)]
async fn create_change_set_refused_while_rolling_back() {
    run("rollback-in-progress").await;
}

#[tokio::test(start_paused = true)]
async fn update_that_rolls_back() {
    run("update-rolls-back").await;
}

#[tokio::test(start_paused = true)]
async fn paginated_change_set_with_replacements() {
    run("replacements").await;
}

// F2: `--output json` lines are `json.dumps` text (`", "` / `": "`, ensure_ascii).
#[tokio::test(start_paused = true)]
async fn json_output_create() {
    run("create-json").await;
}

#[tokio::test(start_paused = true)]
async fn json_output_replacements() {
    run("replacements-json").await;
}

/// Documented deviation (r3-deploy.md): upstream's `describe_changeset` has no row
/// for an `Import` change and dies with `KeyError: 'Import'` after the table header.
/// Rust prints the row instead. Same requests; same stdout up to the header.
#[tokio::test(start_paused = true)]
async fn import_action_prints_a_row_where_upstream_raises_key_error() {
    let (golden, got_stdout, got_err) = replay("import-action").await;
    assert_eq!(golden["error"].as_str(), Some("'Import'"));
    assert_eq!(got_err, None);
    let want = golden["stdout"].as_str().unwrap();
    assert!(
        got_stdout.starts_with(want),
        "stdout diverges before the change rows:\n{got_stdout}"
    );
    let rest = &got_stdout[want.len()..];
    assert!(
        rest.lines().next().is_some_and(|l| l.starts_with("Import")
            && l.contains("Imported")
            && l.contains("AWS::S3::Bucket")),
        "{rest}"
    );
}
