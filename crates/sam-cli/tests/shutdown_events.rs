//! Review r10/w5 F3: `--shutdown` really sends the SHUTDOWN event. Upstream prints nothing
//! on stop, so the `mode:shutdown` M2 cases cannot see it; this test watches Docker events
//! for the invoke container while the sam-rs binary runs those cases through the M2
//! harness. With `--shutdown` the container must get `kill` with `signal=15` (`docker
//! stop`) before `destroy`; without it, only a force-remove (no SIGTERM), for
//! `local invoke`, `local start-api` and `local start-lambda`.
//!
//! Needs Docker, RIE (`SAM_RS_RIE_DIR`, or the embedded copy with `bundled-rie`) and the local `public.ecr.aws/lambda/python:3.13-x86_64`
//! image (the cases use `--skip-pull-image`); without them it is skipped, and fails under
//! `SAM_RS_STRICT=1` / `CI`.

#[path = "m2/harness.rs"]
mod harness;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use bollard::query_parameters::{EventsOptions, InspectContainerOptions};
use futures_util::StreamExt;

const IMAGE: &str = "public.ecr.aws/lambda/python:3.13-x86_64";

fn ready() -> bool {
    let image = std::process::Command::new("docker")
        .args(["image", "inspect", IMAGE])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    let rie = std::env::var_os("SAM_RS_RIE_DIR").is_some() || sam_local::docker::BUNDLED_RIE;
    let ok = image && rie;
    let ci = ["SAM_RS_STRICT", "CI", "SAM_RS_REQUIRE_DOCKER"]
        .iter()
        .any(|k| std::env::var(k).is_ok_and(|v| !v.is_empty() && v != "0" && v != "false"));
    if !ok {
        assert!(
            !ci,
            "Docker with {IMAGE} and the RIE (embedded, or SAM_RS_RIE_DIR) are required (strict/CI mode)"
        );
        println!("SKIP: Docker, {IMAGE} or the RIE (embedded, or SAM_RS_RIE_DIR) unavailable");
    }
    ok
}

fn case(id: &str, shutdown: bool) -> harness::Case {
    let mut c = harness::cases()
        .into_iter()
        .find(|c| c.id == id)
        .unwrap_or_else(|| panic!("no case {id}"));
    if !shutdown {
        let args = c.spec["args"].as_array_mut().unwrap();
        args.retain(|a| a != "--shutdown");
    }
    c
}

/// The lifecycle actions (`kill` carries its signal, e.g. `kill:15`) of every lambda
/// container that mounts a path under `mine`, by container id.
type Seen = BTreeMap<String, Vec<String>>;

/// Run `c` on the sam-rs binary while recording Docker events of its own containers:
/// only containers whose bind mounts live under `mine` (this test's TMPDIR) count, so
/// other sessions' lambda containers on the same daemon are ignored.
async fn run_watched(c: harness::Case, mine: &Path) -> (serde_json::Value, Seen) {
    let docker = bollard::Docker::connect_with_local_defaults().unwrap();
    let since = format!(
        "{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - 1
    );
    let filters = HashMap::from([
        ("type".to_string(), vec!["container".to_string()]),
        (
            "label".to_string(),
            vec!["sam.cli.container.type=lambda".to_string()],
        ),
    ]);
    let mut events = docker.events(Some(EventsOptions {
        since: Some(since),
        until: None,
        filters: Some(filters),
    }));
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_sam"));
    let id = c.id.clone();
    let run = tokio::task::spawn_blocking(move || {
        harness::run_case(&c, &harness::Side::Rust { bin }).unwrap_or_else(|e| panic!("{id}: {e}"))
    });
    tokio::pin!(run);
    let mut seen = Seen::new();
    let mut foreign = Vec::<String>::new();
    let mut result = None;
    loop {
        let all_destroyed =
            !seen.is_empty() && seen.values().all(|a| a.iter().any(|x| x == "destroy"));
        if result.is_some() && all_destroyed {
            break;
        }
        let ev = tokio::select! {
            r = &mut run, if result.is_none() => { result = Some(r.unwrap()); continue; }
            e = events.next() => e,
            _ = tokio::time::sleep(Duration::from_secs(15)), if result.is_some() => break,
        };
        let Some(Ok(ev)) = ev else { break };
        let Some(actor) = ev.actor else { continue };
        let Some(cid) = actor.id else { continue };
        let action = ev.action.unwrap_or_default();
        if foreign.contains(&cid) {
            continue;
        }
        if action == "create" {
            let info = docker
                .inspect_container(&cid, None::<InspectContainerOptions>)
                .await;
            let ours = info.ok().and_then(|i| i.mounts).is_some_and(|m| {
                m.iter().any(|m| {
                    m.source
                        .as_deref()
                        .is_some_and(|s| Path::new(s).starts_with(mine))
                })
            });
            if !ours {
                foreign.push(cid);
                continue;
            }
            seen.insert(cid.clone(), Vec::new());
        }
        let Some(actions) = seen.get_mut(&cid) else {
            continue;
        };
        actions.push(match action.as_str() {
            "kill" => format!(
                "kill:{}",
                actor
                    .attributes
                    .as_ref()
                    .and_then(|a| a.get("signal"))
                    .map(String::as_str)
                    .unwrap_or("?")
            ),
            _ => action,
        });
    }
    (result.expect("case finished"), seen)
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_sends_sigterm_before_removal() {
    if !ready() {
        return;
    }
    // A TMPDIR of our own: the harness work dirs (and so every bind mount of the cases'
    // containers) live under it, which tells our containers from other sessions'.
    let tmp = tempfile::Builder::new()
        .prefix("shutdown-events-")
        .tempdir()
        .unwrap();
    let mine = tmp.path().canonicalize().unwrap();
    std::env::set_var("TMPDIR", &mine);
    let mut failed = Vec::new();

    for id in [
        "local-invoke/shutdown",
        "local-start-api/shutdown",
        "local-start-lambda/shutdown",
    ] {
        for shutdown in [true, false] {
            let (r, seen) = run_watched(case(id, shutdown), &mine).await;
            println!("{id} shutdown={shutdown}: {seen:?}");
            let what = format!("{id} shutdown={shutdown}: {seen:?}\n{r}");
            assert_eq!(r["exit_code"], 0, "{what}");
            assert_eq!(seen.len(), 1, "one invoke container expected: {what}");
            let actions = seen.values().next().unwrap();
            let sigterm = actions.iter().position(|a| a == "kill:15");
            let destroy = actions.iter().position(|a| a == "destroy");
            assert!(destroy.is_some(), "container removed: {what}");
            // Every mode is checked before failing, so one run names all that regress.
            if shutdown && !sigterm.is_some_and(|k| Some(k) < destroy) {
                failed.push(format!(
                    "--shutdown must docker stop (kill signal=15) before destroy: {what}"
                ));
            } else if !shutdown && sigterm.is_some() {
                failed.push(format!("no SIGTERM without --shutdown: {what}"));
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n\n"));
}
