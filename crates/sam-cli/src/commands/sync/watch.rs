//! `sam sync --watch` (`samcli/lib/sync/watch_manager.py`, `continuous_sync_flow_executor.py`,
//! `samcli/lib/utils/resource_trigger.py`): an infra sync first (unless `--code`), then the
//! template files and every resource's code (CodeUri / DockerContext / ContentUri folders,
//! definition files) are watched. A template change queues an infra sync; a code change
//! queues that resource's sync flow, run 1 s later (deduplicated). Ctrl-C stops the watch
//! (`run` in `sync.rs`), and the command succeeds.
//!
//! shortcut: changes are found by polling (every 0.5 s: file sizes and mtimes under each
//! watched folder, the parsed content of watched files) instead of watchdog's inotify
//! observer; switch to an event-based watcher if large trees make polling costly.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

use sam_deploy::sync_flows::{self as flows, Flow, FlowError, Handled};
use sam_local::providers::FunctionProvider;

use super::{common, flow_context, infra_round, Cleanup, CmdResult, InfraOutcome, Invocation};

const POLL: Duration = Duration::from_millis(500);
/// `DEFAULT_WAIT_TIME`: a code change's flow runs this long after the change.
const DEFAULT_WAIT_TIME: Duration = Duration::from_secs(1);
/// `DEFAULT_WATCH_IGNORED_RESOURCES`.
const DEFAULT_IGNORED: &[&str] = &[r"^.*\.aws-sam.*$", r"^.*node_modules.*$"];

const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const CYAN: &str = "\x1b[36m";
const RED: &str = "\x1b[31m";
const RESET: &str = "\x1b[0m";

/// What a watched path triggers.
#[derive(Clone)]
enum Target {
    /// A stack template: an infra sync.
    Template,
    /// A resource's code: its sync flow.
    Code(String),
}

/// One watched path and its last fingerprint.
struct Watch {
    path: PathBuf,
    /// A folder (recursive, with the ignore regexes) or one file whose parsed content
    /// counts (`DefinitionValidator`).
    dir: bool,
    ignore: Vec<regex::Regex>,
    target: Target,
    last: Option<String>,
}

impl Watch {
    /// A folder's entries (`path size mtime`), or a file's parsed content; `None` when the
    /// path is missing (or the file does not parse: a change to it is not reported).
    fn fingerprint(&self) -> Option<String> {
        if self.dir {
            if !self.path.is_dir() {
                return None;
            }
            let mut out = Vec::new();
            walk(&self.path, &self.ignore, &mut out);
            out.sort();
            Some(out.join("\n"))
        } else {
            let text = std::fs::read_to_string(&self.path).ok()?;
            let v =
                sam_template::yaml::load_template(&text, sam_template::yaml::LoadMode::Cli).ok()?;
            Some(v.to_string())
        }
    }
}

fn walk(dir: &Path, ignore: &[regex::Regex], out: &mut Vec<String>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        let s = p.display().to_string();
        if ignore.iter().any(|r| r.is_match(&s)) {
            continue;
        }
        let Ok(m) = e.metadata() else { continue };
        let mtime = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        out.push(format!("{s} {} {mtime}", m.len()));
        if m.is_dir() {
            walk(&p, ignore, out);
        }
    }
}

/// `WatchManager`.
struct Manager<'a> {
    inv: &'a Invocation,
    template: &'a Path,
    stack_name: &'a str,
    s3_bucket: &'a str,
    aws: &'a common::Aws,
    dependency_layer: bool,
    disable_infra_syncs: bool,
    watch_exclude: BTreeMap<String, Vec<String>>,
    watches: Vec<Watch>,
    ctx: Option<flows::Context>,
    /// `ContinuousSyncFlowExecutor`'s delayed queue: (flow, when it may run, the infra
    /// build's result a queued-up code sync uses).
    queue: Vec<(Flow, Instant, Option<Arc<flows::BuildResult>>)>,
    waiting_infra_sync: bool,
}

pub(super) async fn run(
    inv: &Invocation,
    template: &Path,
    stack_name: &str,
    s3_bucket: &str,
    aws: &common::Aws,
    cleanup: &mut Cleanup,
    dependency_layer: bool,
) -> CmdResult {
    let watch_exclude = watch_exclude(inv)?;
    let mut m = Manager {
        inv,
        template,
        stack_name,
        s3_bucket,
        aws,
        dependency_layer,
        disable_infra_syncs: inv.flag("code"),
        watch_exclude,
        watches: Vec::new(),
        ctx: None,
        queue: Vec::new(),
        waiting_infra_sync: false,
    };
    cleanup.watching = true;
    // `start`.
    m.queue_infra_sync();
    if m.disable_infra_syncs {
        m.start_sync(cleanup).await?;
        eprintln!("{GREEN}Sync watch started.{RESET}");
    }
    let mut first_sync = true;
    let mut next_infra_check = Instant::now();
    loop {
        // `_start`: the infra sync check runs every second.
        if Instant::now() >= next_infra_check {
            if m.waiting_infra_sync {
                m.execute_infra_sync(cleanup, first_sync).await?;
            }
            first_sync = false;
            next_infra_check = Instant::now() + Duration::from_secs(1);
        }
        m.poll_triggers();
        m.run_ready_flows().await;
        tokio::time::sleep(POLL).await;
    }
}

impl Manager<'_> {
    /// `queue_infra_sync`.
    fn queue_infra_sync(&mut self) {
        if self.disable_infra_syncs {
            eprintln!(
                "{YELLOW}You have enabled the --code flag, which limits sam sync updates to code changes only. To do a complete infrastructure and code sync, remove the --code flag.{RESET}"
            );
            return;
        }
        self.waiting_infra_sync = true;
    }

    /// `_start_sync`: fresh stacks and physical ids, the template and code triggers, and
    /// the code sync executor.
    async fn start_sync(&mut self, cleanup: &mut Cleanup) -> CmdResult {
        self.watches.clear();
        let state = cleanup.state.take().unwrap_or_default();
        let ctx = match flow_context(
            self.inv,
            self.template,
            self.stack_name,
            self.s3_bucket,
            self.aws,
            state.clone(),
            None,
        )
        .await
        {
            Ok(c) => c,
            Err(e) => {
                cleanup.state = Some(state);
                return Err(e);
            }
        };
        self.add_template_triggers(&ctx);
        self.add_code_triggers(&ctx);
        self.ctx = Some(ctx);
        Ok(())
    }

    /// The flows' sync state back into `cleanup` (an infra sync or the exit writes it).
    fn stop_code_sync(&mut self, cleanup: &mut Cleanup) {
        self.queue.clear();
        if let Some(ctx) = self.ctx.take() {
            cleanup.state = Some(ctx.state);
        }
    }

    fn add_template_triggers(&mut self, ctx: &flows::Context) {
        let stacks = ctx.stacks.clone();
        self.add_template_triggers_for(&stacks);
    }

    fn add_template_triggers_for(&mut self, stacks: &[sam_local::providers::Stack]) {
        for s in stacks {
            let path = common::abspath(Path::new(&s.location));
            let w = Watch {
                path: path.clone(),
                dir: false,
                ignore: Vec::new(),
                target: Target::Template,
                last: None,
            };
            // `TemplateTrigger.validate_template`.
            let last = w.fingerprint();
            if last.is_none() {
                eprintln!(
                    "{YELLOW}Template validation failed for {} in {}{RESET}",
                    s.location, s.name
                );
            }
            self.watches.push(Watch { last, ..w });
        }
    }

    /// `_add_code_triggers` (`CodeTriggerFactory.create_trigger`).
    fn add_code_triggers(&mut self, ctx: &flows::Context) {
        let base = match &ctx.base_dir {
            Some(b) => common::abspath(b),
            None => common::abspath(self.template.parent().unwrap_or(Path::new("."))),
        };
        let functions = FunctionProvider::new(ctx.stacks.clone()).ok();
        for id in flows::all_resource_ids(&ctx.stacks) {
            let Some(resource) = ctx.resource(&id) else {
                continue;
            };
            let ty = resource["Type"].as_str().unwrap_or("").to_owned();
            let mut ignore: Vec<String> = DEFAULT_IGNORED.iter().map(|s| s.to_string()).collect();
            for e in self.watch_exclude.get(&id).into_iter().flatten() {
                ignore.push(format!("^.*{e}.*$"));
            }
            let ignore: Vec<regex::Regex> = ignore
                .iter()
                .filter_map(|r| regex::Regex::new(r).ok())
                .collect();
            let missing_uri = || {
                eprintln!(
                    "{YELLOW}CodeTrigger not created as CodeUri or DefinitionUri is missing for {id}.{RESET}"
                )
            };
            let not_found = || {
                eprintln!(
                    "{YELLOW}CodeTrigger not created as {id} is not found or is with a remote location (S3/ECR).{RESET}"
                )
            };
            let (path, dir) = match ty.as_str() {
                "AWS::Lambda::Function" | "AWS::Serverless::Function" => {
                    let Some(f) = functions.as_ref().and_then(|p| p.get(&id)) else {
                        not_found();
                        continue;
                    };
                    let uri = if resource["Properties"]["PackageType"].as_str() == Some("Image") {
                        f.metadata
                            .as_ref()
                            .and_then(|m| m["DockerContext"].as_str().map(str::to_owned))
                    } else {
                        f.codeuri.clone()
                    };
                    let Some(uri) = uri else {
                        missing_uri();
                        continue;
                    };
                    (base.join(uri), true)
                }
                "AWS::Serverless::LayerVersion" | "AWS::Lambda::LayerVersion" => {
                    let prop = if ty == "AWS::Lambda::LayerVersion" {
                        "Content"
                    } else {
                        "ContentUri"
                    };
                    let Some(uri) = resource["Properties"][prop].as_str() else {
                        not_found();
                        continue;
                    };
                    (base.join(uri), true)
                }
                "AWS::Serverless::Api"
                | "AWS::ApiGateway::RestApi"
                | "AWS::Serverless::HttpApi"
                | "AWS::ApiGatewayV2::Api"
                | "AWS::Serverless::StateMachine"
                | "AWS::StepFunctions::StateMachine" => {
                    let prop = match ty.as_str() {
                        "AWS::ApiGateway::RestApi" | "AWS::ApiGatewayV2::Api" => "BodyS3Location",
                        "AWS::StepFunctions::StateMachine" => "DefinitionS3Location",
                        _ => "DefinitionUri",
                    };
                    let Some(file) = resource["Properties"][prop].as_str() else {
                        missing_uri();
                        continue;
                    };
                    (base.join(file), false)
                }
                _ => continue,
            };
            let w = Watch {
                path,
                dir,
                ignore,
                target: Target::Code(id),
                last: None,
            };
            let last = w.fingerprint();
            self.watches.push(Watch { last, ..w });
        }
    }

    /// The observer: report each watched path whose fingerprint changed.
    fn poll_triggers(&mut self) {
        let mut fired = Vec::new();
        for w in &mut self.watches {
            let now = w.fingerprint();
            // A file that stops parsing is no change (`validate_change`); a folder that
            // appears or goes away is (`self_create` / `self_delete`).
            if !w.dir && now.is_none() {
                continue;
            }
            if now != w.last {
                w.last = now;
                fired.push(w.target.clone());
            }
        }
        for t in fired {
            match t {
                Target::Template => self.queue_infra_sync(),
                Target::Code(id) => {
                    // `on_code_change`.
                    let Some(ctx) = &self.ctx else { continue };
                    if self.waiting_infra_sync {
                        continue;
                    }
                    if let Some(f) = flows::create_sync_flow(ctx, &id, self.dependency_layer) {
                        if !self.queue.iter().any(|(q, _, _)| q == &f) {
                            self.queue
                                .push((f, Instant::now() + DEFAULT_WAIT_TIME, None));
                        }
                    }
                }
            }
        }
    }

    /// The executor's step: the flows whose wait is over, with
    /// `_watch_sync_flow_exception_handler`.
    async fn run_ready_flows(&mut self) {
        let now = Instant::now();
        let (ready, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.queue)
            .into_iter()
            .partition(|(_, t, _)| *t <= now);
        self.queue = later;
        if ready.is_empty() {
            return;
        }
        // Each flow keeps the build result it was created with: the queued-up code syncs
        // run from the infra build's artifacts, the code triggers' flows build afresh.
        // shortcut: one executor per build result, in queue order within each (flows are
        // serialized anyway, see `sync_flows`).
        let mut groups: Vec<(Option<Arc<flows::BuildResult>>, flows::Executor)> = Vec::new();
        for (f, _, prebuilt) in ready {
            let i = match groups.iter().position(|(p, _)| p == &prebuilt) {
                Some(i) => i,
                None => {
                    groups.push((prebuilt, flows::Executor::default()));
                    groups.len() - 1
                }
            };
            groups[i].1.add(f);
        }
        let mut infra = false;
        for (prebuilt, executor) in groups {
            infra |= self.run_executor(executor, prebuilt).await;
        }
        if infra {
            self.queue_infra_sync();
        }
    }

    /// One executor's run with `_watch_sync_flow_exception_handler`; true when an infra
    /// sync must follow.
    async fn run_executor(
        &mut self,
        mut executor: flows::Executor,
        prebuilt: Option<Arc<flows::BuildResult>>,
    ) -> bool {
        let Some(ctx) = self.ctx.as_mut() else {
            return false;
        };
        ctx.prebuilt = prebuilt.map(|p| (*p).clone());
        let mut infra = false;
        let mut handler = |e: FlowError| -> Handled {
            match e {
                FlowError::MissingPhysical(_) => {
                    eprintln!(
                        "{YELLOW}Missing physical resource. Infra sync will be started.{RESET}"
                    );
                    infra = true;
                }
                FlowError::InfraSyncRequired(id, reason) => {
                    eprintln!(
                        "{YELLOW}Infra sync is required for {id} due to: {reason}. Infra sync will be started.{RESET}"
                    );
                    infra = true;
                }
                other => eprintln!("{RED}Code sync encountered an error.{RESET}\n{other}"),
            }
            Handled::Logged
        };
        let _ = executor.execute(ctx, &mut handler).await;
        ctx.prebuilt = None;
        infra
    }

    /// `_execute_infra_sync`.
    async fn execute_infra_sync(&mut self, cleanup: &mut Cleanup, first_sync: bool) -> CmdResult {
        eprintln!(
            "{CYAN}Queued infra sync. Waiting for in progress code syncs to complete...{RESET}"
        );
        self.waiting_infra_sync = false;
        self.stop_code_sync(cleanup);
        eprintln!("{CYAN}Starting infra sync.{RESET}");
        let result = infra_round(
            self.inv,
            self.template,
            self.stack_name,
            self.s3_bucket,
            self.aws,
            cleanup,
            first_sync,
        )
        .await;
        match result {
            Err(e) => {
                eprintln!(
                    "{RED}Failed to sync infra. Code sync is paused until template/stack is fixed.{RESET}"
                );
                match &e {
                    super::CmdError::Sam(e) => eprintln!("{e}"),
                    super::CmdError::Usage(m) => eprintln!("{m}"),
                    super::CmdError::Exit(_) => {}
                }
                self.watches.clear();
                match sam_local::providers::get_stacks_with_language_extensions(
                    self.template,
                    &sam_local::providers::StackOptions::default(),
                    super::super::language_extensions_enabled(self.inv),
                ) {
                    Ok((stacks, _)) => self.add_template_triggers_for(&stacks),
                    Err(err) => eprintln!(
                        "Failed to re-add template triggers, will retry on next change: {err}"
                    ),
                }
            }
            Ok(InfraOutcome {
                executed,
                code_sync,
            }) => {
                self.start_sync(cleanup).await?;
                if !executed {
                    // `_queue_up_code_syncs` from the infra build's artifacts.
                    let prebuilt = Arc::new(cleanup.build_result.take().unwrap_or_default());
                    if let Some(ctx) = self.ctx.as_ref() {
                        for id in &code_sync {
                            if let Some(f) = flows::create_sync_flow(ctx, id, self.dependency_layer)
                            {
                                self.queue.push((f, Instant::now(), Some(prebuilt.clone())));
                            }
                        }
                    }
                    eprintln!(
                        "{GREEN}Skipped infra sync as the local template is in sync with the cloud template.{RESET}"
                    );
                    if !code_sync.is_empty() {
                        eprintln!("Required code syncs are queued up.");
                    }
                } else {
                    eprintln!("{GREEN}Infra sync completed.{RESET}");
                }
            }
        }
        Ok(())
    }
}

/// `--watch-exclude` (`SyncWatchExcludeType`): `ResourceId=path` values, merged per
/// resource. Checked before anything runs, as click converts it.
pub(super) fn watch_exclude(inv: &Invocation) -> CmdResult<BTreeMap<String, Vec<String>>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let values: Vec<String> = match inv.get("watch_exclude") {
        Value::Array(a) => a
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        Value::String(s) => vec![s.clone()],
        Value::Object(m) => {
            for (k, v) in m {
                let list = out.entry(k.clone()).or_default();
                match v {
                    Value::Array(a) => {
                        list.extend(a.iter().filter_map(|x| x.as_str().map(str::to_owned)))
                    }
                    Value::String(s) => list.push(s.clone()),
                    _ => {}
                }
            }
            return Ok(out);
        }
        _ => Vec::new(),
    };
    for v in values {
        let parts: Vec<&str> = v.split('=').collect();
        match parts.as_slice() {
            [id, path] if !id.is_empty() && !path.is_empty() => {
                out.entry((*id).to_owned()).or_default().push((*path).to_owned())
            }
            _ => {
                return Err(super::CmdError::Usage(format!(
                    "Invalid value for '{v}': Argument must be a key, value pair in the format Key=Value."
                )))
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir_watch(path: &Path, extra: &[&str]) -> Watch {
        let mut ignore: Vec<String> = DEFAULT_IGNORED.iter().map(|s| s.to_string()).collect();
        ignore.extend(extra.iter().map(|e| format!("^.*{e}.*$")));
        Watch {
            path: path.to_path_buf(),
            dir: true,
            ignore: ignore
                .iter()
                .map(|r| regex::Regex::new(r).unwrap())
                .collect(),
            target: Target::Code("F".into()),
            last: None,
        }
    }

    /// review-r10-w6: build output, node_modules and `--watch-exclude` paths never fire a
    /// code trigger; a source edit does.
    #[test]
    fn code_trigger_ignores_build_dirs_and_excludes() {
        let tmp = tempfile::tempdir().unwrap();
        let code = tmp.path().join("hello");
        std::fs::create_dir_all(code.join(".aws-sam/build")).unwrap();
        std::fs::create_dir_all(code.join("node_modules/x")).unwrap();
        std::fs::create_dir_all(code.join("tmp-out")).unwrap();
        std::fs::write(code.join("app.py"), "a").unwrap();
        let w = dir_watch(&code, &["tmp-out"]);
        let before = w.fingerprint();
        std::fs::write(code.join(".aws-sam/build/x.py"), "b").unwrap();
        std::fs::write(code.join("node_modules/x/i.js"), "b").unwrap();
        std::fs::write(code.join("tmp-out/o"), "b").unwrap();
        assert_eq!(
            w.fingerprint(),
            before,
            "ignored paths changed the fingerprint"
        );
        std::fs::write(code.join("app.py"), "changed").unwrap();
        assert_ne!(w.fingerprint(), before, "a source edit was not seen");
    }

    /// A definition file that stops parsing is no change; a parsed-content change is.
    #[test]
    fn file_trigger_reports_parsed_changes_only() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("api.yaml");
        std::fs::write(&f, "a: 1\n").unwrap();
        let w = Watch {
            path: f.clone(),
            dir: false,
            ignore: Vec::new(),
            target: Target::Template,
            last: None,
        };
        let before = w.fingerprint();
        assert!(before.is_some());
        std::fs::write(&f, "a: 1   # comment\n").unwrap();
        assert_eq!(w.fingerprint(), before, "a comment-only edit fired");
        std::fs::write(&f, "a: [\n").unwrap();
        assert_eq!(
            w.fingerprint(),
            None,
            "an unparsable file must read as no fingerprint"
        );
        std::fs::write(&f, "a: 2\n").unwrap();
        assert_ne!(w.fingerprint(), before);
    }
}
