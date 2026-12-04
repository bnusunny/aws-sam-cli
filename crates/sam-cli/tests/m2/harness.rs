//! M2 per-command checks: each case under `tests/m2/cases/<command>/<case>/` runs one `sam`
//! command line on a copy of its `input/` directory and compares exit code, stdout, stderr,
//! chosen output files and the AWS fake's end state with `expected.json`, which was
//! recorded from Python sam 1.174.1 run the same way (`record`, under `unshare -rn`).
//!
//! `case.json`:
//! - `args`: the command line after `sam`.
//! - `aws`: start the 127.0.0.1 AWS fake and point `AWS_ENDPOINT_URL` at it.
//! - `stacks` / `objects`: fake state before the run (`{"name": "template file in input"}`,
//!   `["bucket/key"]`).
//! - `docker`: needs a Docker daemon (the RIE is the binary's embedded copy, or
//!   `SAM_RS_RIE_DIR`); not run by `cargo test`; without `--docker` skipped, or a failure under
//!   `SAM_RS_STRICT=1`.
//!   Both sides reach the daemon only through [`docker_proxy`] (`DOCKER_HOST`): image pulls
//!   are answered from local images, never from a registry, and routes that would reach a
//!   registry or the network are refused; a refusal fails the case, and so does any image
//!   pull in the daemon's `docker events` during the case (the backstop for pulls the proxy
//!   cannot see, such as a `/build` whose `FROM` image is absent).
//! - Every other case (r16 F1) gets `DOCKER_HOST` pointing at its own ping-only endpoint
//!   ([`docker_proxy::DockerProxy::ping_only`]), never at a real daemon: `/_ping` and
//!   `/version` are answered there, and any other request fails the case ("mark the case
//!   docker"). A case's own `env` may still point `DOCKER_HOST` at a dead socket in `<CASE>`.
//! - `finch` (r11): as `docker`, but on the real Finch daemon ([`FINCH_SOCKET`]): both sides
//!   get `DOCKER_HOST` pointing at a dead socket in the case dir (runtime selection falls
//!   through to Finch) and `__SAM_RS_FINCH_SOCKET` at a no-pull proxy to finch-daemon. Its
//!   `images` must be present in Finch (copied from Docker with `docker save | load`, never
//!   pulled); the backstop is an image listing before and after the run (finch-daemon keeps
//!   no event history). Run only with `--finch`; skipped otherwise, and a failure under
//!   `SAM_RS_STRICT=1`.
//! - `requires`: executables that must be on PATH (`npm`, `cfn-lint`, ...).
//! - `files`: output files to compare (relative to the case work dir).
//! - `unordered`: `requests` and `stderr` compared as multisets ([`unorder`]); only for
//!   runs whose order upstream leaves undefined (concurrent sync flows).
//! - `ignore_stderr`: stderr is not compared (debug logs, tool output); with
//!   `stderr_tail: N` its last N lines still are.
//! - `stdin`: text fed to stdin (default: none, closed).
//! - `seed`: JSON state of the fake's JSON services before the run, by signing name
//!   (`logs`, `xray`, `serverlessrepo`, `lambda`, `schemas`, `states`, `apigateway` (v1 and v2), `cloudcontrolapi`, `kinesis`, `sqs`), plus
//!   `cloudformation.physical.<LogicalId>` physical ids for stack resources.
//! - `requests`: compare the JSON services' requests (method, path, query, sorted body).
//! - `state`: JSON services whose end state is compared (`["schemas"]`).
//! - `server`: the command is a long-running server (`local start-api`, `start-lambda`).
//!   `<PORT>` (and `<DEBUG_PORT>`, for `--debug-port`) in `args` become free 127.0.0.1
//!   ports below the ephemeral range (see `free_port`); once the port accepts connections
//!   the harness sends `server.requests` in order (`{"method", "path", "headers", "body"}`,
//!   HTTP/1.1 with `Connection: close`), then SIGINT, and records every response's status,
//!   headers (lower-cased names, sorted; `Date`, `Server` and `server.ignore_headers`
//!   dropped) and body under `responses`. `server.ready_timeout` (seconds, default 120).
//!   `server.tls`: the harness writes a fresh self-signed certificate for 127.0.0.1 to
//!   `ssl/cert.pem` and `ssl/key.pem` in the work dir (both sides; pass them with
//!   `--ssl-cert-file/--ssl-key-file`) and sends the requests over HTTPS, trusting only it.
//!   A request entry `{"write_file": path, "content": text, "wait_ms": n}` is no request:
//!   it writes the file (relative to the work dir) and waits (code-watching cases).
//!   Signal tests: `server.signal` (`INT`/`TERM`), `server.signal_on_stderr` (signal once
//!   stderr shows this text), `server.signal_after_ms` (signal while the requests run), and
//!   `server.count_containers` (record `containers_left`: containers mounting the work dir
//!   after exit, then remove them; sam-rs must leave 0, Python's count is informational).
//!   A count_containers failure carries sam-rs's stderr (its last 60 lines), even with
//!   `ignore_stderr`. A side still running 30 s after `server.signal` is SIGKILLed; for
//!   sam-rs that is a failure (`sigkilled`), whatever the counts say.
//!   `<DURABLE_ARN>` in a request's path or body is the `X-Amz-Durable-Execution-Arn` of the
//!   latest earlier response that had one (a durable invoke, then its execution endpoints).
//! - `normalize`: extra `[regex, replacement]` pairs applied on both sides (request ids,
//!   epoch times in echoed events).
//! - `paired_lines`: `[[a, b], ..]` regexes; sam-rs's stderr must have as many lines
//!   matching `a` as `b` (e.g. one `START RequestId` per `END RequestId`, where
//!   `normalize` removes START lines because Python drops some at random).
//! - `sort_lines`: a regex; each run of consecutive matching lines is sorted on both sides
//!   (start-api's "Mounting … at" list comes from a Python `set`: its order changes with
//!   the hash seed, see analysis/fix-r7-cli-local.md).
//! - `durable`: start the 127.0.0.1 durable-emulator fake (`fake_durable.rs`, state from this
//!   key) and point `DURABLE_EXECUTIONS_EXTERNAL_EMULATOR_PORT` at it on both sides (`port`
//!   overrides the value); its received requests are compared as `durable_requests`.
//! - `env`: extra environment variables for both sides, applied last so they win (`AWS_*` and
//!   `HOME` refused; `__SAM_CLI_APP_DIR` only inside `<CASE>`). `<PATH>` in a value is the
//!   harness's own PATH (a case prepends `<CASE>/bin` for a fake tool such as `hg`).
//! - `args` may name `<FAKE>` (the AWS fake's endpoint, with `aws`) and `<CASE>` (the work
//!   dir): the fake serves case files at `<FAKE>/m2-static<CASE>/<file>` (`fake/http_static.rs`).
//! - `aws_config`: a file in `input` that becomes `AWS_CONFIG_FILE` for the child on both
//!   sides (test profiles for `--profile` cases; `~/.aws` is never read).
//! - `aws_access_keys`: add the access key ids that signed requests to the fake's state.
//! - `request_headers`: compare the JSON services' x-amz-* request headers and SigV4
//!   signing region per request (the `requests` lines show neither).
//! - `sts_fails`: the fake's STS `GetCallerIdentity` fails instead of answering.
//! - `no_region`: no `AWS_DEFAULT_REGION` on either side (the region comes only from
//!   `--region`, samconfig or the case's `aws_config`, else there is none).
//! - `stdout_closed`: stdout is a pipe whose reader is already closed (every write gets
//!   EPIPE); stdout is then recorded as empty.
//! - `installation_id`: `~/.aws-sam/metadata.json` starts with this `installationId`, so
//!   the managed stack template (which embeds it) is the same on both sides.
//! - `cfn_requests`: compare the CloudFormation requests: action and key-sorted form
//!   parameters (Parameters, Capabilities, Tags, RoleARN, NotificationARNs, TemplateURL, ...),
//!   in call order, polling reads left out. S3 uploads are compared by `aws_state.objects`.
//! - `hang`: requests whose fake log line starts with this (`CFN CreateStack`, `S3 PUT`)
//!   are held unanswered for 15 s, then refused (with `interrupt_*`).
//! - `interrupt_after_ms`: send SIGINT (Ctrl-C) to the child after this many ms; with
//!   `interrupt_on`, counted from the first fake request line containing that text. A child
//!   still running `interrupt_kill_after_ms` (default 30000) after the SIGINT is SIGKILLed
//!   with its whole process group (such a case's child is spawned as a group leader).
//! - `edit_on` (r10 W6b, `sync --watch`): `{"on", "after_ms", "file", "append"}`: once the
//!   fake logs a request line containing `on`, wait `after_ms`, then append `append` to
//!   `file` (in the work dir), so a watcher sees one source change at the same point on both
//!   sides.
//! - `list_dirs`: directories (relative to the work dir) whose entry names are compared.
//! - `signer_fails`: every AWS Signer job the fake runs ends `Failed`.
//! - `strip_tracebacks`: drop the Python tracebacks upstream logs with `LOG.error(...,
//!   exc_info=e)` from stderr (both sides; sam-rs prints the log line and the error only).
//! - `registry`: start a throwaway `registry:2` container published only on
//!   `127.0.0.1:<random port>` (Docker cases only). `<REGISTRY>` in the args and in the
//!   input's text files becomes its `127.0.0.1:<port>`; the fake's ECR
//!   `GetAuthorizationToken` names it as the proxy endpoint, so image pushes stay on the
//!   host. The container is removed after the run.
//! - `cleanup_images`: image references (`m2-...`) removed before and after each run, so
//!   both sides build from a cold cache and nothing is left behind.
//! - `build_images`: `[tag, context dir]` pairs built (`docker build`) before the run.
//! - `load_images`: `docker save` archives in the input loaded before the run (a fixed
//!   image id on both sides). Each archive tag `repo:tag` is retagged `repo<RUN>:tag` for the
//!   run and the fixed tag dropped; list `repo<RUN>:tag` in `cleanup_images`.
//! - `<RUN>` (r13): in any spec string and in the input's text files, this run's own token
//!   ([`run_token`], `-m2run<pid>x<seq>`), so every image a case creates (`DockerTag:
//!   v1<RUN>`, `ImageUri: m2-li-image<RUN>:v1`, its `cleanup_images`) is unique to the run and
//!   two m2 runs on one daemon never share or remove each other's images. The token is
//!   removed from every compared output, so results read as if the case had no token.
//! - `failed_build_containers` (r13): `{"ancestor": image, "cmd": "/bin/sh -c ..."}`: the
//!   legacy builder keeps a failed `RUN` step's container on both sides; after the run the
//!   harness removes exactly those ([`select_failed_build_containers`]) and logs the count.
//! - `cold_build_cache` (r13): the case's recorded legacy-builder log shows uncached steps,
//!   which another m2 run building the same Dockerfile at the same time would turn into
//!   `Using cache`; such cases hold one host-wide [`HostLock`] per daemon
//!   ([`cold_build_lock_path`]: under `/tmp`, keyed by the daemon socket, whatever the
//!   caller's environment) for the whole run, so they never overlap across m2 processes
//!   (other cases still run concurrently).
//! - `signal`: `{"after": "<text>", "sig": "INT" | "TERM"}`: once the child's stdout or
//!   stderr contains `after`, wait `delay_ms` (default 1000) and send it the signal (Ctrl-C
//!   tests). Stdin stays open until the child exits, so a prompt waits for the signal.
//! - `images`: images a Docker case needs locally (build images, `FROM` bases, the RIE
//!   base). The harness never pulls: a missing one fails the case with "pre-pull ...", and
//!   every Docker case must pass `--skip-pull-image` where the command has it.
//! - Docker cases may not name a real registry: their args and input text files must not
//!   mention `amazonaws.com` (pushes go only to `<REGISTRY>`, the 127.0.0.1 registry).
//! - `image_files`: `{"image": tag, "prefix": "var/task/"}`: after the run, the image's
//!   files under `prefix` (`docker create` + `docker export`), each as `path` plus its kind
//!   and a sha256 of its content or link target (Docker cases; the image content that id and
//!   digest normalization would otherwise hide).
//! - `check_leftovers`: add `leftovers` to the result: how many containers created during the
//!   run that mount something under the work dir still exist, and how many `tmp-<32 hex>`
//!   dirs remain under it (Docker cases; any leftover container is removed afterwards).
//! - `managed_stacks`: `{"name": {"template": file in input, "parameters": {k: v}}}`,
//!   stacks a managed-stack deploy left (`ManagedStackSource` tag, evaluated outputs).
//! - `oidc_providers`: IAM OIDC identity provider ARNs the fake lists.
//! - `oidc_offline`: why a case whose `--oidc-provider-url` is a real host never fetches
//!   it (it fails earlier); without it such a case is refused, as sam-rs runs outside the
//!   netns.
//! - `outside_sandbox`: paths (absolute, or relative to the work dir) a traversal case aims
//!   at past its sandbox; the run fails if one exists afterwards. Every run also fails when
//!   anything appears beside its sandbox root (a `../` past it) or in the real HOME.
//! - `app_templates_cache`: pre-seed `~/.aws-sam/aws-sam-cli-app-templates` (the shared dir
//!   `sam init` reuses when its `git rev-parse HEAD` is the pinned commit) as a symlink to
//!   the local snapshot `<upstream>/aws-sam-cli-app-templates`. Without it, `sam init`
//!   clones, which git rewrites to the snapshot (below).
//! - `tree`: directories (relative to the work dir) whose every file is compared, as
//!   `relpath -> "<mode> <sha256>"` (`files` gives the full text of chosen ones).
//!
//! Git never reaches the network: every case runs with `GIT_CONFIG_*` set so that the two
//! GitHub template repos (`aws-sam-cli-app-templates`, `aws-sam-cli-pipeline-init-templates`)
//! clone from the snapshots under the upstream dir, and any other `https://` remote is
//! rewritten to a path that does not exist. `<CASE>`, `<ROOT>` and `<UPSTREAM>` in `env`
//! values expand to the work dir, the temp root and the upstream dir.
//! `<FAKE>` in `args` expands to the AWS fake's endpoint (`http://127.0.0.1:<port>`).
//!
//! M2 markers (they decide how a case counts, see [`report`]):
//! - `covers`: coverage tags of `coverage.json` this case exercises (`samconfig`,
//!   `profile`, `region` and `error` are also derived from the args and the result).
//! - `gap`: the case exercises a refused mode (`commands::REFUSED_MODES`) or a documented
//!   known difference (the value says which); it is expected to fail, does not count for
//!   the core-path reading and blocks the strict one.
//! - `help`: a `--help` text case; it counts like any other case and is also summed on the
//!   `HELP TEXT` line.
//! - `divergence`: an accepted difference (upstream crashes with a traceback); not counted.
//!   It needs `sam_rs_expect` (e.g. `{"exit_code": 1, "stderr": ""}`): sam-rs's own result
//!   must equal it key by key, so only the documented sam-rs behaviour is accepted.
//! - `hand_recorded`: expected.json is not oracle-recorded; the value is the re-record plan.
//!
//! - `setup_args`: command lines run before `args` in the same work dir, output discarded
//!   (a first `build --cached`, so the case's run hits the cache).
//!
//! Docker cases run outside the netns. Both sides always start the AWS fake and point
//! `AWS_ENDPOINT_URL` at it, so the STS call for `AWS::AccountId` (and any other call) reaches
//! the fake and never real AWS.
//!
//! Normalization (both sides): the work dir becomes `<CASE>`, the fake's address `<FAKE>`,
//! `samcli-deploy<digits>` `samcli-deploy<TS>`, and real-clock timestamps (within 16 h of
//! now) `<TIME shape offset Δ>` ([`normalize_times`]); seeded timestamps are compared as is.
//! `samcli-deploy<digits>` `samcli-deploy<TS>`, the registry's
//! `<REGISTRY>`, v4 UUIDs (build graph keys, `.aws-sam/deps/<uuid>`) `<UUID>`,
//! `SAM_CONTAINER_ID: <64 hex>` `SAM_CONTAINER_ID: <ID>` and the image pull's progress dots
//! (`container image....`) `container image<DOTS>`. CPython's one-time `GetPassWarning` (a
//! warnings line naming the interpreter's `getpass.py`, printed when a hidden prompt reads a
//! non-terminal stdin) is dropped: it is the interpreter's, not sam's. Docker cases only (see
//! [`normalize_docker`]): image / container ids and digests, the push progress block, and
//! the RIE runtime's `Failed to get next invocation. No Response from endpoint` line, which a
//! `docker rm -f` makes it print on some runs only (r14).
//! Real-clock timestamps (within 16 h of now) become `<TIME shape offset Δ>`
//! ([`normalize_times`]); seeded timestamps are compared as is.

#![allow(dead_code)]

#[path = "docker_proxy.rs"]
pub mod docker_proxy;
#[path = "fake_aws.rs"]
pub mod fake_aws;
#[path = "fake_durable.rs"]
pub mod fake_durable;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Map, Value};

/// `tests/m2/cases` (the author's and the reviewer's cases), or `M2_CASES_DIR`.
pub fn cases_dir() -> PathBuf {
    std::env::var_os("M2_CASES_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/m2/cases"))
}

/// `SAM_UPSTREAM_DIR`, else the nearest ancestor `upstream/` of this crate.
pub fn upstream_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("SAM_UPSTREAM_DIR") {
        return Some(PathBuf::from(d));
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .map(|a| a.join("upstream"))
        .find(|d| d.join("aws-sam-cli").is_dir())
}

/// The template repos' GitHub URLs and their snapshot directory names under the upstream dir.
pub const TEMPLATE_REPOS: &[(&str, &str)] = &[
    (
        "https://github.com/aws/aws-sam-cli-app-templates",
        "aws-sam-cli-app-templates",
    ),
    (
        "https://github.com/aws/aws-sam-cli-pipeline-init-templates.git",
        "aws-sam-cli-pipeline-init-templates",
    ),
];

/// `GIT_CONFIG_*` for a child: the template repos clone from their snapshots, every other
/// https remote fails (a nonexistent local path), and no system/global git config is read.
fn git_offline_env(cmd: &mut Command, upstream: &Path) {
    let mut pairs: Vec<(String, String)> = TEMPLATE_REPOS
        .iter()
        .map(|(url, dir)| {
            (
                format!("url.file://{}.insteadOf", upstream.join(dir).display()),
                (*url).to_owned(),
            )
        })
        .collect();
    pairs.push((
        "url.file:///nonexistent-m2-offline/.insteadOf".into(),
        "https://".into(),
    ));
    cmd.env("GIT_CONFIG_NOSYSTEM", "1");
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null");
    cmd.env("GIT_CONFIG_COUNT", pairs.len().to_string());
    for (i, (k, v)) in pairs.into_iter().enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{i}"), k);
        cmd.env(format!("GIT_CONFIG_VALUE_{i}"), v);
    }
}

/// `relpath -> "<mode> <sha256>"` of every file under `dir` (symlinks as `link <target>`).
fn tree_digest(dir: &Path) -> Value {
    use sha2::{Digest, Sha256};
    fn walk(base: &Path, d: &Path, out: &mut Map<String, Value>) {
        let Ok(rd) = std::fs::read_dir(d) else { return };
        for e in rd.flatten() {
            let p = e.path();
            let rel = p
                .strip_prefix(base)
                .unwrap_or(&p)
                .to_string_lossy()
                .into_owned();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_symlink() {
                let t = std::fs::read_link(&p).unwrap_or_default();
                out.insert(rel, Value::String(format!("link {}", t.display())));
            } else if ft.is_dir() {
                walk(base, &p, out);
            } else {
                use std::os::unix::fs::PermissionsExt;
                let mode = e
                    .metadata()
                    .map(|m| m.permissions().mode() & 0o111)
                    .unwrap_or(0);
                let body = std::fs::read(&p).unwrap_or_default();
                let exec = if mode != 0 { "x" } else { "-" };
                out.insert(
                    rel,
                    Value::String(format!("{exec} {}", hex::encode(Sha256::digest(&body)))),
                );
            }
        }
    }
    if !dir.exists() {
        return Value::Null;
    }
    let mut out = Map::new();
    walk(dir, dir, &mut out);
    let sorted: BTreeMap<String, Value> = out.into_iter().collect();
    json!(sorted)
}

#[derive(Debug, Clone)]
pub struct Case {
    /// `<command>/<case>`.
    pub id: String,
    /// The command path (`local invoke`; `local start lambda` for `local-start-lambda`, so
    /// the report matches cases by directory instead).
    pub command: String,
    pub dir: PathBuf,
    pub spec: Value,
}

impl Case {
    pub fn args(&self) -> Vec<String> {
        self.spec["args"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect()
    }
    fn flag(&self, k: &str) -> bool {
        self.spec[k].as_bool().unwrap_or(false)
    }
    pub fn docker(&self) -> bool {
        self.flag("docker")
    }
    /// r11: runs on the real Finch daemon ([`FINCH_SOCKET`]) instead of Docker.
    pub fn finch(&self) -> bool {
        self.flag("finch")
    }
    /// Needs a container daemon (Docker or Finch): run outside the netns, with the AWS fake.
    pub fn container(&self) -> bool {
        self.docker() || self.finch()
    }
    /// r16: runs in `m2 check`'s one serial lane, in case order: a container case, or one
    /// whose spec drives the daemon through the harness's own `docker` CLI. Every other case
    /// may run beside others (`M2_JOBS`): it starts no container and shares nothing writable.
    pub fn daemon_lane(&self) -> bool {
        // A dotted key is nested (`server.count_containers` is `{"server": {"count_containers"}}`).
        const DAEMON_KEYS: [&str; 9] = [
            "check_leftovers",
            "image_files",
            "build_images",
            "load_images",
            "cleanup_images",
            "registry",
            "failed_build_containers",
            "cold_build_cache",
            "server.count_containers",
        ];
        self.container()
            || DAEMON_KEYS.iter().any(|k| {
                k.split('.')
                    .try_fold(&self.spec, |v, part| v.get(part))
                    .is_some()
            })
    }
    pub fn requires(&self) -> Vec<String> {
        self.spec["requires"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect()
    }
    pub fn expected_path(&self) -> PathBuf {
        self.dir.join("expected.json")
    }
    fn marker(&self, k: &str) -> Option<String> {
        match &self.spec[k] {
            Value::String(s) => Some(s.clone()),
            Value::Bool(true) => Some(String::new()),
            _ => None,
        }
    }
    /// The refused mode this case exercises.
    pub fn gap(&self) -> Option<String> {
        self.marker("gap")
    }
    pub fn help(&self) -> bool {
        self.flag("help")
    }
    pub fn divergence(&self) -> Option<String> {
        self.marker("divergence")
    }
    pub fn hand_recorded(&self) -> Option<String> {
        self.marker("hand_recorded")
    }
    /// Counts toward a command's reading (not an accepted divergence).
    pub fn counted(&self) -> bool {
        self.divergence().is_none()
    }
    /// Coverage tags: explicit `covers`, plus `samconfig` (a samconfig file in the input or
    /// `--config-env`/`--config-file`), `profile`, `region`, and `error` / `success` from the
    /// recorded exit code.
    pub fn covers(&self) -> Vec<String> {
        let mut out: Vec<String> = self.spec["covers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        let args = self.args();
        let has = |a: &str| args.iter().any(|x| x == a);
        let input = self.dir.join("input");
        if has("--config-env")
            || has("--config-file")
            || ["samconfig.toml", "samconfig.yaml", "samconfig.yml"]
                .iter()
                .any(|f| input.join(f).exists())
        {
            out.push("samconfig".into());
        }
        if has("--profile") {
            out.push("profile".into());
        }
        if has("--region") {
            out.push("region".into());
        }
        let code = std::fs::read_to_string(self.expected_path())
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v["exit_code"].as_i64());
        match code {
            Some(0) => out.push("success".into()),
            Some(_) => out.push("error".into()),
            None => {}
        }
        out
    }
}

/// `coverage.json`: per command, the coverage tags its case set must hit.
pub fn required_coverage() -> BTreeMap<String, Vec<String>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/m2/coverage.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let v: Value = serde_json::from_str(&text).expect("coverage.json parses");
    v.as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| !k.starts_with('_'))
        .map(|(k, tags)| {
            let tags = tags
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t.as_str().map(str::to_owned))
                .collect();
            (k.clone(), tags)
        })
        .collect()
}

/// Every case, sorted by id. The command is the case's parent directory name with `-` as
/// the separator (`local-invoke` -> `local invoke`, `local-generate-event` ->
/// `local generate-event`).
pub fn cases() -> Vec<Case> {
    let mut out = Vec::new();
    let Ok(groups) = std::fs::read_dir(cases_dir()) else {
        return out;
    };
    for g in groups.flatten() {
        let gname = g.file_name().to_string_lossy().into_owned();
        let Ok(items) = std::fs::read_dir(g.path()) else {
            continue;
        };
        for c in items.flatten() {
            let spec_path = c.path().join("case.json");
            let Ok(text) = std::fs::read_to_string(&spec_path) else {
                continue;
            };
            let spec: Value = serde_json::from_str(&text)
                .unwrap_or_else(|e| panic!("{}: {e}", spec_path.display()));
            out.push(Case {
                id: format!("{gname}/{}", c.file_name().to_string_lossy()),
                command: command_of(&gname),
                dir: c.path(),
                spec,
            });
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// The command a case directory names: the leaf whose path joined by `-` is `dir`
/// (`local-generate-event` -> `local generate-event`).
fn command_of(dir: &str) -> String {
    sam_cli::spec::leaves()
        .find(|l| l.path.join("-") == dir)
        .map(|l| l.path.join(" "))
        .unwrap_or_else(|| dir.replace('-', " "))
}

/// Which `sam` runs.
pub enum Side {
    /// Python sam 1.174.1 through `sam_oracle.py` (pinned to the upstream checkouts).
    Python { upstream: PathBuf },
    /// The sam-rs binary.
    Rust { bin: PathBuf },
}

/// What a run produced, normalized.
pub fn run_case(case: &Case, side: &Side) -> Result<Value, String> {
    // r13: `<RUN>` in the spec and the input becomes this run's own token, so image names a
    // case creates never clash with another run's on the shared daemon.
    let run = run_token();
    let case = &with_run_token(case, &run);
    // The harness's own `docker` CLI bookkeeping talks to this case's daemon.
    let _daemon = DaemonScope::enter(case.finch());
    if case.container() {
        let _t = Phase::start(PHASE_PREFLIGHT);
        docker_preflight(case)?;
    }
    let work = tempfile::Builder::new()
        .prefix("m2-")
        .tempdir()
        .map_err(|e| e.to_string())?;
    // A stable, resolved path: the work dir is what both sides print. The sandbox `root`
    // (case dir, home, tmp) is one level inside the temp dir, so anything a run writes past
    // `root` (`../` traversal) lands beside it, where the sandbox check below finds it.
    let outer = work.path().canonicalize().map_err(|e| e.to_string())?;
    let root = outer.join("sandbox");
    std::fs::create_dir(&root).map_err(|e| e.to_string())?;
    let cwd = root.join("case");
    copy_tree(&case.dir.join("input"), &cwd).map_err(|e| format!("copy input: {e}"))?;
    substitute_tree(&cwd, "<RUN>", &run).map_err(|e| format!("substitute: {e}"))?;
    let home = root.join("home");
    std::fs::create_dir_all(&home).map_err(|e| e.to_string())?;
    if let Some(id) = case.spec["installation_id"].as_str() {
        let dir = home.join(".aws-sam");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let meta = json!({ "installationId": id }).to_string();
        std::fs::write(dir.join("metadata.json"), meta).map_err(|e| e.to_string())?;
    }
    // Each case has its own TMPDIR, so nothing a side writes under (or `../` from) its temp
    // dir lands in the harness's TMPDIR or the other cases'.
    let tmpdir = root.join("tmp");
    std::fs::create_dir_all(&tmpdir).map_err(|e| e.to_string())?;
    let upstream = upstream_dir().ok_or("no upstream dir (set SAM_UPSTREAM_DIR)")?;
    if case.flag("app_templates_cache") {
        let shared = home.join(".aws-sam");
        std::fs::create_dir_all(&shared).map_err(|e| e.to_string())?;
        std::os::unix::fs::symlink(
            upstream.join("aws-sam-cli-app-templates"),
            shared.join("aws-sam-cli-app-templates"),
        )
        .map_err(|e| format!("seed app templates: {e}"))?;
    }
    if case.spec.get("signal").is_some() && case.spec.get("server").is_some() {
        return Err("`signal` and `server` do not combine (use `server.signal`)".into());
    }
    let tls = if case.spec["server"]["tls"].as_bool() == Some(true) {
        Some(write_tls_cert(&cwd)?)
    } else {
        None
    };

    // r13 `cold_build_cache`: held from the image cleanup before the run to the one after it
    // (declared first, so dropped last), so no other m2 run's identical build is in the
    // daemon's layer cache meanwhile.
    let _cold = if case.flag("cold_build_cache") {
        let daemon = if case.finch() {
            PathBuf::from(FINCH_SOCKET)
        } else {
            docker_proxy::daemon_socket()?
        };
        Some(HostLock::acquire(&cold_build_lock_path(&daemon))?)
    } else {
        None
    };
    let daemon_setup = Phase::start(PHASE_DAEMON);
    let images = ImageCleanup(
        case.spec["cleanup_images"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
    );
    images.remove();
    for f in case.spec["load_images"].as_array().into_iter().flatten() {
        let p = cwd.join(f.as_str().unwrap_or(""));
        load_image_for_run(case, &p, &run)?;
    }
    for b in case.spec["build_images"].as_array().into_iter().flatten() {
        // `[tag, context dir in input]`: a runnable image the case needs (an Image function's
        // `ImageUri`); list the tag in `cleanup_images`.
        let (tag, dir) = (b[0].as_str().unwrap_or(""), b[1].as_str().unwrap_or("."));
        if !tag.starts_with("m2") {
            return Err(format!("build_images tag must be an m2 image: {tag}"));
        }
        docker_cli(&[
            "build",
            "-q",
            "-t",
            tag,
            &cwd.join(dir).display().to_string(),
        ])?;
    }
    let registry = if case.flag("registry") {
        if !case.docker() {
            return Err("`registry` needs a Docker case".into());
        }
        let r = Registry::start()?;
        substitute_tree(&cwd, "<REGISTRY>", &r.addr).map_err(|e| format!("substitute: {e}"))?;
        Some(r)
    } else {
        None
    };
    drop(daemon_setup);

    let fake = if case.flag("aws") || case.container() {
        let f = fake_aws::FakeAws::start().map_err(|e| format!("fake: {e}"))?;
        if let Some(r) = &registry {
            f.set_registry(&r.addr);
        }
        for (name, file) in case.spec["stacks"].as_object().into_iter().flatten() {
            let t = std::fs::read_to_string(cwd.join(file.as_str().unwrap_or("")))
                .map_err(|e| format!("stack template: {e}"))?;
            f.put_stack(name, &t);
        }
        for o in case.spec["objects"].as_array().into_iter().flatten() {
            let s = o.as_str().unwrap_or("");
            let (b, k) = s.split_once('/').unwrap_or((s, ""));
            f.put_object(b, k, b"m2");
        }
        f.seed(&case.spec["seed"]);
        if case.flag("sts_fails") {
            f.fail_sts();
        }
        if let Some(a) = case.spec["hang"].as_str() {
            f.hang(a);
        }
        if case.flag("signer_fails") {
            f.fail_signer();
        }
        for (name, m) in case.spec["managed_stacks"]
            .as_object()
            .into_iter()
            .flatten()
        {
            let t = std::fs::read_to_string(cwd.join(m["template"].as_str().unwrap_or("")))
                .map_err(|e| format!("managed stack template: {e}"))?;
            let params: Vec<(String, String)> = m["parameters"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_owned()))
                .collect();
            f.put_managed_stack(name, &t, &params);
        }
        for a in case.spec["oidc_providers"].as_array().into_iter().flatten() {
            f.put_oidc_provider(a.as_str().unwrap_or(""));
        }
        oidc_offline(case)?;
        Some(f)
    } else {
        None
    };

    // r10 W6b: Docker cases reach the daemon only through the no-pull proxy (both sides).
    // The backstop's window: `docker events` pulls from here to the end of the run.
    // r11: a Finch case's proxy forwards to finch-daemon; its backstop is the image listing.
    let docker_t0 = std::time::SystemTime::now();
    let finch_images_before = {
        let _t = Phase::start(PHASE_PULL_GUARD);
        case.finch().then(finch_image_refs).transpose()?
    };
    let daemon_setup = Phase::start(PHASE_DAEMON);
    let docker_proxy = if case.container() {
        let daemon = if case.finch() {
            PathBuf::from(FINCH_SOCKET)
        } else {
            docker_proxy::daemon_socket()?
        };
        Some(docker_proxy::DockerProxy::start(&daemon).map_err(|e| format!("docker proxy: {e}"))?)
    } else {
        None
    };
    // r16 F1: a case that is neither a Docker nor a Finch case never gets a real daemon's
    // socket, whichever thread runs it: its DOCKER_HOST is a ping-only endpoint (a runtime
    // that is up), and any other request to it fails the case below.
    let ping_only = if case.container() {
        None
    } else {
        Some(
            docker_proxy::DockerProxy::ping_only()
                .map_err(|e| format!("ping-only endpoint: {e}"))?,
        )
    };
    let durable = match case.spec.get("durable") {
        Some(d) => Some(fake_durable::FakeDurable::start(d).map_err(|e| format!("fake: {e}"))?),
        None => None,
    };
    let emulator = CaseEmulator::for_case(case)?;
    drop(daemon_setup);
    let port = if case.spec.get("server").is_some() {
        free_port().map_err(|e| format!("free port: {e}"))?
    } else {
        0
    };
    // `<DEBUG_PORT>`: a per-run `--debug-port` (a fixed number collides with every other
    // run of the case on the shared Docker daemon).
    let debug_port = if case.spec["args"]
        .as_array()
        .is_some_and(|a| a.iter().any(|v| v.as_str() == Some("<DEBUG_PORT>")))
    {
        free_port().map_err(|e| format!("free port: {e}"))?
    } else {
        0
    };

    // One command line of this side, with the case's environment (`setup_args` and the
    // case's own run use the same).
    let command = |args: &[String]| -> Result<Command, String> {
        let mut cmd = match side {
            Side::Python { upstream } => {
                let mut c = Command::new("python3");
                c.arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/m2/sam_oracle.py"));
                // Every AWS call goes to the fake; a case without one gets a closed loopback
                // port. This matters for Docker cases, which oracle_docker.sh records outside
                // the netns: a stray call (STS for AccountId) must never reach real AWS.
                match &fake {
                    Some(f) => {
                        c.args(["--endpoint", &f.endpoint()]);
                    }
                    None if case.container() => {
                        c.args(["--endpoint", "http://127.0.0.1:9"]);
                    }
                    None => {}
                }
                if let Some(cfg) = case.spec["aws_config"].as_str() {
                    c.arg("--aws-config").arg(cwd.join(cfg));
                }
                if case.flag("no_region") {
                    c.arg("--no-region");
                }
                c.arg("--");
                c.env_clear();
                c.env("PYTHONPATH", upstream.join("aws-sam-cli"));
                // sam_oracle.py pins samcli, samtranslator and aws_lambda_builders to the
                // checkouts here (scripts/upstream_pins.py); PYTHONPATH alone let
                // samtranslator resolve to site-packages.
                c.env("SAM_UPSTREAM_DIR", upstream);
                c
            }
            Side::Rust { bin } => {
                let mut c = Command::new(bin);
                c.env_clear();
                // Static dummy credentials and region, set here in code: the binary never sees
                // the caller's AWS setup, and every AWS call goes to the fake.
                c.env("AWS_ACCESS_KEY_ID", "testing");
                c.env("AWS_SECRET_ACCESS_KEY", "testing");
                if !case.flag("no_region") {
                    c.env("AWS_DEFAULT_REGION", "us-east-1");
                }
                match case.spec["aws_config"].as_str() {
                    Some(cfg) => c.env("AWS_CONFIG_FILE", cwd.join(cfg)),
                    None => c.env("AWS_CONFIG_FILE", "/dev/null"),
                };
                c.env("AWS_SHARED_CREDENTIALS_FILE", "/dev/null");
                c.env("AWS_EC2_METADATA_DISABLED", "true");
                // Every AWS call goes to the fake; a case without one gets a closed loopback
                // port, so a stray call (STS for AccountId) fails fast like Python's in the
                // netns, and never reaches real AWS.
                match &fake {
                    Some(f) => c.env("AWS_ENDPOINT_URL", f.endpoint()),
                    None => c.env("AWS_ENDPOINT_URL", "http://127.0.0.1:9"),
                };
                // The fake OIDC TLS server is on 443 only inside a netns (fake/oidc.rs).
                if fake.is_some() && fake_aws::oidc::tls_port() != 443 {
                    c.env(
                        "SAM_RS_OIDC_TLS_PORT",
                        fake_aws::oidc::tls_port().to_string(),
                    );
                }
                c
            }
        };
        cmd.args(args.iter().map(|a| {
            let a = a.replace("<PORT>", &port.to_string());
            let a = a.replace("<DEBUG_PORT>", &debug_port.to_string());
            // `<FAKE>` (the AWS fake's endpoint) and `<CASE>` (the work dir): a URL the
            // fake's static server answers (`<FAKE>/m2-static<CASE>/x.zip`).
            let a = match &fake {
                Some(f) => a.replace("<FAKE>", &f.endpoint()),
                None => a,
            };
            let a = a.replace("<CASE>", &cwd.display().to_string());
            match &registry {
                Some(r) => a.replace("<REGISTRY>", &r.addr),
                None => a,
            }
        }));
        if let Some(d) = &durable {
            let port = case.spec["durable"]["port"]
                .as_str()
                .map_or_else(|| d.port().to_string(), str::to_owned);
            cmd.env("DURABLE_EXECUTIONS_EXTERNAL_EMULATOR_PORT", port);
        }
        if let Some(e) = &emulator {
            e.apply(&mut cmd);
        }
        cmd.current_dir(&cwd);
        cmd.env("PATH", std::env::var("PATH").unwrap_or_default());
        // GlobalConfig.config_dir (`metadata.json`: installation id, accelerate opt-ins; the
        // app-templates clone) is
        // `__SAM_CLI_APP_DIR`, else `$HOME/.aws-sam`: both point into the case's temp home.
        cmd.env("HOME", &home);
        cmd.env("__SAM_CLI_APP_DIR", home.join(".aws-sam"));
        cmd.env("TMPDIR", &tmpdir);
        cmd.env("LANG", "C.UTF-8");
        cmd.env("SAM_CLI_TELEMETRY", "0");
        cmd.env("SAM_CLI_POLL_DELAY", "0.1");
        // Per-case environment (both sides). AWS_* is refused: credentials and endpoints are
        // set only by the harness and sam_oracle.py.
        git_offline_env(&mut cmd, &upstream);
        for k in ["DOCKER_HOST", "SAM_RS_RIE_DIR"] {
            if let Ok(v) = std::env::var(k) {
                cmd.env(k, v);
            }
        }
        // Neither side ever talks to the host's Finch socket directly: by default the Finch
        // socket is one that does not exist (sam_oracle.py points upstream's platform handler
        // at the same variable). A Docker case may use its proxy as a Finch stand-in
        // (`<DOCKER_PROXY>`); a Finch case gets the proxy to the real Finch daemon.
        cmd.env(
            "__SAM_RS_FINCH_SOCKET",
            format!("unix://{}/no-finch.sock", root.display()),
        );
        if let Some(p) = &docker_proxy {
            if case.finch() {
                // Runtime selection with Docker unavailable: a dead DOCKER_HOST inside the
                // case, never a change on the host.
                cmd.env(
                    "DOCKER_HOST",
                    format!("unix://{}/no-docker.sock", root.display()),
                );
                cmd.env("__SAM_RS_FINCH_SOCKET", p.docker_host());
            } else {
                cmd.env("DOCKER_HOST", p.docker_host());
            }
        }
        if let Some(p) = &ping_only {
            cmd.env("DOCKER_HOST", p.docker_host());
        }
        // The case's own environment wins (a case may point TMPDIR into its work dir).
        for (k, v) in case.spec["env"].as_object().into_iter().flatten() {
            // A case may move the app dir, but only into its own work dir.
            let app_dir_in_case =
                k == "__SAM_CLI_APP_DIR" && v.as_str().is_some_and(|v| v.starts_with("<CASE>"));
            if k.starts_with("AWS_")
                || k == "HOME"
                || (k == "__SAM_CLI_APP_DIR" && !app_dir_in_case)
            {
                return Err(format!("case env may not set {k}"));
            }
            let v = v
                .as_str()
                .unwrap_or("")
                .replace("<CASE>", &cwd.display().to_string())
                .replace("<ROOT>", &root.display().to_string())
                .replace("<UPSTREAM>", &upstream.display().to_string())
                // r10 W4: `PATH=<CASE>/bin:<PATH>` puts a case's fake tool (terraform) first.
                .replace("<PATH>", &std::env::var("PATH").unwrap_or_default());
            let proxy = docker_proxy.as_ref().filter(|_| case.docker());
            let v = match proxy {
                Some(p) => v.replace("<DOCKER_PROXY>", &p.docker_host()),
                None => v,
            };
            // DOCKER_HOST and a Finch stand-in are the case's own socket or the Docker case's
            // proxy, never the host's Finch (or Docker) socket directly, in every case (a netns
            // case too); a Finch case's sockets are the harness's.
            if (k == "__SAM_RS_FINCH_SOCKET" || k == "DOCKER_HOST")
                && (case.finch() || !finch_stand_in_allowed(&v, &cwd, proxy.map(|p| p.socket())))
            {
                return Err(format!("case env may not point {k} at {v}"));
            }
            cmd.env(k, v);
        }
        cmd.stdin(Stdio::piped()).stderr(Stdio::piped());
        if case.flag("stdout_closed") {
            // A reader that went away before the first write (`sam logs --tail | head -0`):
            // every write to stdout fails with EPIPE. A socket pair, not `std::io::pipe`
            // (Rust 1.87, above the MSRV): a write whose peer is closed also fails with EPIPE.
            let (reader, writer) =
                std::os::unix::net::UnixStream::pair().map_err(|e| format!("pipe: {e}"))?;
            drop(reader);
            cmd.stdout(std::os::fd::OwnedFd::from(writer));
        } else {
            cmd.stdout(Stdio::piped());
        }
        Ok(cmd)
    };
    let spawn =
        |args: &[String]| -> Result<(std::process::Child, std::process::ChildStdin), String> {
            let mut cmd = command(args)?;
            // Its own process group, so every hard kill (the interrupter's, a case timeout's,
            // the server driver's) reaches what it started too: sync's `sam build` child,
            // npm or pip, the docker CLI, Python sam's subprocesses (r16 re-review R2).
            // SIGINT and the `signal` spec's signal still go to it alone.
            {
                use std::os::unix::process::CommandExt;
                cmd.process_group(0);
            }
            let mut child = cmd.spawn().map_err(|e| format!("spawn: {e}"))?;
            if matches!(side, Side::Rust { .. }) {
                RUST_PIDS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(child.id());
            }
            let mut stdin = child.stdin.take().expect("piped stdin");
            if let Some(s) = case.spec["stdin"].as_str() {
                let _ = stdin.write_all(s.as_bytes());
            }
            Ok((child, stdin))
        };

    let real_home = {
        let _t = Phase::start(PHASE_HOME_GUARD);
        real_home_state()
    };
    let side_phase = match side {
        Side::Rust { .. } => PHASE_RS,
        Side::Python { .. } => PHASE_PY,
    };
    let side_time = Phase::start(side_phase);
    // `setup_args`: command lines run first in the same work dir (output discarded), e.g. a
    // first `build --cached` so the case's own run finds the cache.
    for setup in case.spec["setup_args"].as_array().into_iter().flatten() {
        let a: Vec<String> = setup
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        let (mut child, stdin) = spawn(&a)?;
        drop(stdin);
        let what = format!("{}: setup {}", case.id, a.join(" "));
        let out = child.stdout.take().map(capture);
        let err = child.stderr.take().map(capture);
        wait_bounded(&mut child, case_limit(case), &what, true)?;
        let tail = std::time::Duration::from_secs(60);
        for c in out.into_iter().chain(err) {
            c.join_within(tail, &what)?;
        }
    }
    drop(side_time);
    let before = {
        let _t = Phase::start(PHASE_DAEMON);
        case.flag("check_leftovers")
            .then(|| docker_cli(&["ps", "-aq", "--no-trunc"]))
            .transpose()?
    };
    let side_time = Phase::start(side_phase);
    let (mut child, stdin) = spawn(&case.args())?;
    let interrupter = case.spec["interrupt_after_ms"].as_u64().map(|ms| {
        let pid = child.id();
        let on = case.spec["interrupt_on"].as_str().map(str::to_owned);
        let kill_ms = case.spec["interrupt_kill_after_ms"]
            .as_u64()
            .unwrap_or(30_000);
        let fake = fake.clone();
        std::thread::spawn(move || interrupt(pid, ms, kill_ms, on.as_deref(), fake.as_ref()))
    });
    let editor = case.spec.get("edit_on").map(|e| {
        let on = e["on"].as_str().unwrap_or("").to_owned();
        let after = e["after_ms"].as_u64().unwrap_or(0);
        let file = cwd.join(e["file"].as_str().unwrap_or(""));
        let append = e["append"].as_str().unwrap_or("").to_owned();
        let fake = fake.clone();
        let pid = child.id();
        std::thread::spawn(move || edit_on(pid, &on, after, &file, &append, fake.as_ref()))
    });
    let mut responses = None;
    // The server driver had to SIGKILL the side (still running 30 s after its signal).
    let mut sigkilled = false;
    let limit = case_limit(case);
    let what = format!("{}: the command", case.id);
    let out = match case.spec.get("signal") {
        Some(sig) => wait_with_signal(child, sig, stdin, limit, &what)?,
        None => {
            drop(stdin);
            // `stdout_closed`: the child's stdout is the closed socket pair, nothing to capture.
            let stdout = child.stdout.take().map(capture);
            let stderr = capture(child.stderr.take().expect("piped stderr"));
            responses = case.spec.get("server").map(|server| {
                let client = Client {
                    port,
                    tls: tls.clone(),
                    cwd: cwd.clone(),
                };
                drive_server(&mut child, &client, server, &stderr.0, &mut sigkilled)
            });
            let status = wait_bounded(&mut child, limit, &what, true)?;
            let tail = std::time::Duration::from_secs(60);
            std::process::Output {
                status,
                stdout: stdout
                    .map(|c| c.join_within(tail, &what))
                    .transpose()?
                    .unwrap_or_default(),
                stderr: stderr.join_within(tail, &what)?,
            }
        }
    };
    drop(side_time);
    let daemon_cleanup = Phase::start(PHASE_DAEMON);
    let leftovers = match &before {
        Some(b) => Some(leftovers(b, &cwd)?),
        None => None,
    };
    drop(daemon_cleanup);
    // Review r16 F7: the interrupter's and editor's own time, not daemon work.
    let signal = Phase::start(PHASE_SIGNAL);
    if let Some(t) = editor {
        t.join()
            .map_err(|_| "edit thread panicked".to_owned())?
            .map_err(|e| format!("edit_on: {e}"))?;
    }
    if let Some(t) = interrupter {
        t.join()
            .map_err(|_| "interrupt thread panicked".to_owned())?
            .map_err(|e| format!("interrupt: {e}"))?;
    }
    drop(signal);
    let daemon_cleanup = Phase::start(PHASE_DAEMON);
    // r13: the failed `RUN` step's container the legacy builder keeps (both sides). An error
    // is returned only after the rest of the case's container bookkeeping (review r13 n4).
    let failed_build = case.spec.get("failed_build_containers").map(|spec| {
        let raw = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        remove_failed_build_containers(spec, &raw, docker_t0, std::time::SystemTime::now())
    });
    if let Some(Ok(n)) = &failed_build {
        eprintln!(
            "m2: {}: removed {n} failed-build container(s) the run left",
            case.id
        );
    }
    // `server.count_containers`: Docker containers left behind that mount this case's work
    // dir (each side must remove all of its own). Counted, then removed.
    let containers_left = case.spec["server"]["count_containers"]
        .as_bool()
        .unwrap_or(false)
        .then(|| remove_case_containers(&root));
    // r11: a Finch case removes what either side left on finch-daemon (only containers that
    // mount this case's work dir, i.e. ones this run created).
    if case.finch() && containers_left.is_none() {
        let n = remove_case_containers(&root);
        if n > 0 {
            eprintln!(
                "m2: {}: removed {n} Finch container(s) the run left",
                case.id
            );
        }
    }
    drop(daemon_cleanup);
    let real_home_after = {
        let _t = Phase::start(PHASE_HOME_GUARD);
        real_home_state()
    };
    // A stat or listing that failed says nothing about the run (review r14 m2).
    let home_errors = real_home_errors(&real_home, &real_home_after);
    let mut changed = if home_errors.is_empty() {
        real_home_changes(&real_home, &real_home_after)
    } else {
        Vec::new()
    };
    // Writes outside the sandbox: next to `root`, and the case's `outside_sandbox` paths
    // (absolute, or relative to the case dir: a traversal's target past the temp dir).
    for e in std::fs::read_dir(&outer).into_iter().flatten().flatten() {
        if e.file_name() != "sandbox" {
            changed.push(format!(
                "{} appeared outside the sandbox",
                e.path().display()
            ));
        }
    }
    for p in case.spec["outside_sandbox"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let p = cwd.join(p.as_str().unwrap_or(""));
        if std::fs::symlink_metadata(&p).is_ok() {
            changed.push(format!("{} appeared outside the sandbox", p.display()));
        }
    }
    if let Some(p) = &docker_proxy {
        let mut why: Vec<String> = p
            .intercepted()
            .into_iter()
            .filter(|l| l.contains("refused"))
            .map(|l| format!("the Docker proxy {l}"))
            .collect();
        // Backstop: a pull the proxy cannot see (a `/build` whose `FROM` image is absent
        // pulls inside the daemon). Read-only; another session's pull on the shared daemon
        // shows up here too (loudly, by image name).
        let _t = Phase::start(PHASE_PULL_GUARD);
        match &finch_images_before {
            None => why.extend(
                image_pulls_between(docker_t0, std::time::SystemTime::now())?
                    .into_iter()
                    .map(|img| format!("docker events: the daemon pulled {img} during the case")),
            ),
            Some(before) => why.extend(
                finch_unexpected_images(case, before, &finch_image_refs()?)
                    .into_iter()
                    .map(|img| format!("Finch: image {img} appeared during the case")),
            ),
        }
        if !why.is_empty() {
            if !changed.is_empty() {
                why.push(format!(
                    "and the run wrote outside its sandbox: {}",
                    changed.join(", ")
                ));
            }
            return Err(format!(
                "{}: registry access in a test (tests never pull or reach a registry): {}",
                case.id,
                why.join("; ")
            ));
        }
    }
    if let Some(p) = &ping_only {
        let reached = p.intercepted();
        if !reached.is_empty() {
            let mut why = reached.join("; ");
            if !changed.is_empty() {
                why.push_str(&format!(
                    "; and the run wrote outside its sandbox: {}",
                    changed.join(", ")
                ));
            }
            return Err(format!(
                "{}: not a Docker or Finch case, but the run reached the container daemon \
                 beyond /_ping (mark the case docker): {why}",
                case.id
            ));
        }
    }
    if !home_errors.is_empty() {
        let mut why = format!(
            "{}: environment error, not a sandbox escape: the real-HOME guard could not stat or list {}",
            case.id,
            home_errors.join(", ")
        );
        if !changed.is_empty() {
            why.push_str(&format!(
                "; and the run wrote outside its sandbox: {}",
                changed.join(", ")
            ));
        }
        return Err(why);
    }
    if !changed.is_empty() {
        return Err(format!(
            "{}: the run wrote outside its sandbox (the real HOME must stay untouched): {}",
            case.id,
            changed.join(", ")
        ));
    }

    let endpoint = fake.as_ref().map(|f| f.addr.to_string());
    let upstream_s = upstream.display().to_string();
    let extra: Vec<(regex::Regex, String)> = case.spec["normalize"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let re = regex::Regex::new(p[0].as_str()?).ok()?;
            Some((re, p[1].as_str()?.to_owned()))
        })
        .collect();
    let durable_port = durable.as_ref().map(|d| format!("localhost:{}", d.port()));
    let sort_lines = case.spec["sort_lines"]
        .as_str()
        .and_then(|r| regex::Regex::new(r).ok());
    let reg_addr = registry.as_ref().map(|r| r.addr.clone());
    let docker = case.container();
    let norm = |s: &str| {
        let mut s = normalize(s, &root, endpoint.as_deref(), &run)
            .replace(&format!("127.0.0.1:{port}"), "127.0.0.1:<PORT>")
            .replace(&upstream_s, "<UPSTREAM>");
        if let Some(a) = &reg_addr {
            s = s.replace(a.as_str(), "<REGISTRY>");
        }
        if docker {
            s = normalize_docker(&s);
        }
        for (re, to) in &extra {
            s = re.replace_all(&s, to.as_str()).into_owned();
        }
        if let Some(p) = &durable_port {
            s = s.replace(p.as_str(), "localhost:<DURABLE>");
        }
        if let Some(e) = &emulator {
            s = e.normalize(&s);
        }
        if let Some(re) = &sort_lines {
            s = sort_line_runs(&s, re);
        }
        s
    };
    let mut files = Map::new();
    for f in case.spec["files"].as_array().into_iter().flatten() {
        let rel = f.as_str().unwrap_or("");
        let v = match std::fs::read(cwd.join(rel)) {
            Ok(b) => Value::String(norm(&String::from_utf8_lossy(&b))),
            Err(_) => Value::Null,
        };
        files.insert(rel.to_owned(), v);
    }
    let mut result = json!({
        "exit_code": out.status.code().unwrap_or(-1),
        "stdout": norm(&String::from_utf8_lossy(&out.stdout)),
    });
    if !case.flag("ignore_stderr") {
        let mut err = norm(&String::from_utf8_lossy(&out.stderr));
        if case.flag("strip_tracebacks") {
            err = strip_tracebacks(&err);
        }
        result["stderr"] = Value::String(err);
    } else if let Some(n) = case.spec["stderr_tail"].as_u64() {
        let all = norm(&String::from_utf8_lossy(&out.stderr));
        let lines: Vec<&str> = all.lines().collect();
        let tail = &lines[lines.len().saturating_sub(n as usize)..];
        result["stderr_tail"] = json!(tail);
    }
    if !files.is_empty() {
        result["files"] = Value::Object(files);
    }
    let mut dirs = Map::new();
    for d in case.spec["list_dirs"].as_array().into_iter().flatten() {
        let rel = d.as_str().unwrap_or("");
        let v = match std::fs::read_dir(cwd.join(rel)) {
            Ok(rd) => {
                let mut names: Vec<String> = rd
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect();
                names.sort();
                json!(names)
            }
            Err(_) => Value::Null,
        };
        dirs.insert(rel.to_owned(), v);
    }
    if !dirs.is_empty() {
        result["dirs"] = Value::Object(dirs);
    }
    if let Some(rs) = responses {
        let rs: Vec<Value> = rs?
            .into_iter()
            .map(|mut r| {
                if let Some(b) = r["body"].as_str().map(&norm) {
                    r["body"] = Value::String(b);
                }
                if let Some(h) = r["headers"].as_object_mut() {
                    for v in h.values_mut() {
                        if let Some(t) = v.as_str().map(&norm) {
                            *v = Value::String(t);
                        }
                    }
                }
                r
            })
            .collect();
        result["responses"] = Value::Array(rs);
    }
    let mut trees = Map::new();
    for d in case.spec["tree"].as_array().into_iter().flatten() {
        let rel = d.as_str().unwrap_or("");
        trees.insert(rel.to_owned(), tree_digest(&cwd.join(rel)));
    }
    if !trees.is_empty() {
        result["tree"] = Value::Object(trees);
    }
    // Only cases that asked for the fake record its state (Docker cases start it on the
    // Python side for safety alone).
    if let Some(f) = fake.as_ref().filter(|_| case.flag("aws")) {
        // `normalize` applies to object keys too (a template whose md5 key covers the
        // fake's endpoint URL, e.g. a nested stack's TemplateURL).
        let mut objects: Vec<String> = f.object_keys().iter().map(|k| norm(k)).collect();
        objects.sort();
        result["aws_state"] = json!({"objects": objects, "stacks": f.stacks()});
        if case.flag("requests") {
            result["requests"] = json!(f
                .service_requests()
                .iter()
                .map(|l| norm(l))
                .collect::<Vec<_>>());
        }
        if let Some(svcs) = case.spec["state"].as_array() {
            let mut m = Map::new();
            for s in svcs.iter().filter_map(Value::as_str) {
                m.insert(s.to_owned(), f.service_state(s));
            }
            result["service_state"] = Value::Object(m);
        }
        let jobs = f.signing_jobs();
        if !jobs.is_empty() {
            result["aws_state"]["signing_jobs"] = json!(jobs);
        }
        if case.flag("aws_access_keys") {
            result["aws_state"]["access_keys"] = json!(f.access_keys());
        }
        if case.flag("cfn_requests") {
            result["cfn_requests"] =
                json!(f.cfn_requests().iter().map(|l| norm(l)).collect::<Vec<_>>());
        }
        if case.flag("request_headers") {
            result["request_headers"] = json!(f
                .request_headers()
                .iter()
                .map(|l| norm(l))
                .collect::<Vec<_>>());
        }
    }
    if let Some(d) = &durable {
        result["durable_requests"] = Value::Array(d.requests());
    }
    if let Some(n) = containers_left {
        result["containers_left"] = json!(n);
        // sam-rs's stderr, kept (not compared, never recorded) so a leak is diagnosable
        // even with `ignore_stderr`.
        if matches!(side, Side::Rust { .. }) {
            result["side_stderr"] = json!(String::from_utf8_lossy(&out.stderr));
        }
    }
    if sigkilled {
        result["sigkilled"] = json!(true);
    }
    // `paired_lines`: [[a, b], ..] regexes; the counts of stderr lines matching each (before
    // `normalize`). sam-rs must print as many `a` lines as `b` lines; Python's counts are
    // informational (it drops START lines at random, see `normalize_note`).
    let raw_err = String::from_utf8_lossy(&out.stderr);
    let mut pairs = Vec::new();
    for p in case.spec["paired_lines"].as_array().into_iter().flatten() {
        let count = |i: usize| {
            p[i].as_str()
                .and_then(|r| regex::Regex::new(&format!("(?m){r}")).ok())
                .map_or(0, |re| re.find_iter(&raw_err).count())
        };
        pairs.push(json!([count(0), count(1)]));
    }
    if !pairs.is_empty() {
        result["paired_lines"] = Value::Array(pairs);
    }
    if let Some(r) = &registry {
        result["registry"] = json!(r
            .contents()
            .iter()
            .map(|t| strip_run(t, &run))
            .collect::<Vec<_>>());
    }
    if let Some(l) = leftovers {
        result["leftovers"] = l;
    }
    if let Some(spec) = case.spec.get("image_files") {
        let _t = Phase::start(PHASE_DAEMON);
        result["image_files"] = image_files(spec)?;
    }
    if case.flag("unordered") {
        unorder(&mut result);
    }
    let _t = Phase::start(PHASE_DAEMON);
    drop(registry);
    drop(images);
    let emulator_removed = emulator.map(CaseEmulator::close).transpose();
    drop(docker_proxy);
    drop(ping_only);
    if let Some(Err(e)) = failed_build {
        return Err(format!("{}: failed_build_containers: {e}", case.id));
    }
    emulator_removed.map_err(|e| format!("{}: durable emulator: {e}", case.id))?;
    Ok(result)
}

/// case.json `unordered`: `requests` and `stderr` lines are compared as multisets (sorted).
/// For runs whose order is not defined upstream: `sam sync` runs independent flows in a
/// thread pool and `get_unique_resource_ids` returns a `set`, so Python's own order changes
/// run to run. Mask the executor's clock with `normalize` as the other sync cases do.
fn unorder(result: &mut Value) {
    if let Some(r) = result["requests"].as_array_mut() {
        r.sort_by_key(|v| v.to_string());
    }
    if let Some(err) = result["stderr"].as_str() {
        let mut lines: Vec<&str> = err.lines().collect();
        lines.sort_unstable();
        result["stderr"] = Value::String(lines.join("\n"));
    }
}

/// The sam-rs side runs outside the netns, so `pipeline bootstrap` must never fetch a real
/// OIDC provider (`thumbprint::generate`): every `--oidc-provider-url` is the fake
/// (`<FAKE>…`), has no scheme or a loopback host, is already listed in `oidc_providers`
/// (no new provider is created), or the case says in `oidc_offline` why it fails earlier.
fn oidc_offline(case: &Case) -> Result<(), String> {
    if case.spec["oidc_offline"].is_string() {
        return Ok(());
    }
    let args: Vec<&str> = case.spec["args"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let urls = args
        .iter()
        .enumerate()
        .filter_map(|(i, a)| match a.split_once('=') {
            Some(("--oidc-provider-url", v)) => Some(v),
            _ if *a == "--oidc-provider-url" => args.get(i + 1).copied(),
            _ => None,
        });
    for url in urls {
        let Some((_, rest)) = url.split_once("://") else {
            continue;
        };
        let host = rest.split(['/', ':']).next().unwrap_or("");
        let listed = case.spec["oidc_providers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|arn| arn.ends_with(&format!("oidc-provider/{rest}")));
        if !(url.starts_with("<FAKE>") || matches!(host, "127.0.0.1" | "localhost") || listed) {
            return Err(format!(
                "{}: --oidc-provider-url {url} could reach the internet (not <FAKE>, not in \
                 oidc_providers); set oidc_offline to why it never fetches",
                case.id
            ));
        }
    }
    Ok(())
}

/// case.json `edit_on`: append to a work-dir file once the fake has logged `on` (+ `after_ms`).
/// Nothing is written once the child has exited.
fn edit_on(
    pid: u32,
    on: &str,
    after_ms: u64,
    file: &Path,
    append: &str,
    fake: Option<&fake_aws::FakeAws>,
) -> Result<(), String> {
    let alive = || Path::new(&format!("/proc/{pid}")).exists();
    let fake = fake.ok_or("edit_on needs \"aws\": true")?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
    while !fake.log().iter().any(|l| l.contains(on)) {
        if !alive() {
            return Ok(());
        }
        if std::time::Instant::now() > deadline {
            return Err(format!("no request matching {on:?} within 600 s"));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    if !sleep_while_alive(after_ms, alive) {
        return Ok(());
    }
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(file)
        .map_err(|e| format!("{}: {e}", file.display()))?;
    f.write_all(append.as_bytes()).map_err(|e| e.to_string())
}

/// case.json `interrupt_after_ms` (+ `interrupt_on`): Ctrl-C (SIGINT, to the child only) `ms`
/// after the start, or after the fake first logs a request line containing `on` (the
/// `cfn_requests` / `requests` line text, e.g. `CFN CreateStack`, `FilterLogEvents`), so the
/// interrupt lands at the same point on both sides however slow the start is. Nothing is
/// sent once the child has exited. A child still alive `kill_ms` after the SIGINT
/// (`interrupt_kill_after_ms`, default 30 s) is killed (SIGKILL): a side that ignores the
/// interrupt (Python sam under strace, §16) ends deterministically instead of hanging.
fn interrupt(
    pid: u32,
    ms: u64,
    kill_ms: u64,
    on: Option<&str>,
    fake: Option<&fake_aws::FakeAws>,
) -> Result<(), String> {
    let alive = || Path::new(&format!("/proc/{pid}")).exists();
    if let Some(on) = on {
        let fake = fake.ok_or("interrupt_on needs \"aws\": true")?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        loop {
            if fake.log().iter().any(|l| l.contains(on)) {
                break;
            }
            if !alive() {
                return Ok(());
            }
            if std::time::Instant::now() > deadline {
                // The run must end (a `--watch` child waits forever): kill its group.
                let _ = Command::new("kill")
                    .args(["-KILL", "--", &format!("-{pid}")])
                    .status_within(HELPER_LIMIT);
                return Err(format!("no request matching {on:?} within 600 s"));
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
    if !sleep_while_alive(ms, alive) {
        return Ok(());
    }
    Command::new("kill")
        .args(["-INT", &pid.to_string()])
        .status_within(HELPER_LIMIT)
        .map_err(|e| format!("kill: {e}"))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(kill_ms);
    while alive() {
        if std::time::Instant::now() > deadline {
            // The child's whole process group (it was spawned as its leader), so nothing it
            // started outlives it. shortcut: `/proc/<pid>` polling has a small pid-reuse
            // window; fine for the harness.
            Command::new("kill")
                .args(["-KILL", "--", &format!("-{pid}")])
                .status_within(HELPER_LIMIT)
                .map_err(|e| format!("kill: {e}"))?;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Ok(())
}

/// r16: sleeps `ms`, or less once `alive` reads false (polled every 20 ms); whether the
/// child is still alive at the end. Same effect as sleeping `ms` and then checking `alive`
/// (nothing is sent to a child that has exited), without waiting out the full delay after
/// the child is gone: `sync --code` cases sleep 60-300 s before a Ctrl-C that a run which
/// finished long before never needs.
fn sleep_while_alive(ms: u64, alive: impl Fn() -> bool) -> bool {
    let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
    loop {
        if !alive() {
            return false;
        }
        let now = std::time::Instant::now();
        if now >= end {
            return true;
        }
        std::thread::sleep((end - now).min(std::time::Duration::from_millis(20)));
    }
}

/// Wait for `child`, sending `spec.sig` once its stdout or stderr contains `spec.after`.
/// `stdin` stays open until the child exits (a prompt waits instead of reading EOF).
fn wait_with_signal(
    mut child: std::process::Child,
    spec: &Value,
    stdin: std::process::ChildStdin,
    limit: std::time::Duration,
    what: &str,
) -> Result<std::process::Output, String> {
    use std::io::Read;
    use std::sync::{Arc, Mutex};
    let after = spec["after"].as_str().unwrap_or("").to_owned();
    let sig = match spec["sig"].as_str() {
        Some(s @ ("INT" | "TERM")) => s.to_owned(),
        other => return Err(format!("signal.sig must be INT or TERM, not {other:?}")),
    };
    let delay = std::time::Duration::from_millis(spec["delay_ms"].as_u64().unwrap_or(1000));
    let pid = child.id().to_string();
    let sent = Arc::new(Mutex::new(false));
    let reader = |mut r: Box<dyn Read + Send>| {
        let (after, sig, pid, sent) = (after.clone(), sig.clone(), pid.clone(), sent.clone());
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                match r.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => b.extend_from_slice(&chunk[..n]),
                }
                if String::from_utf8_lossy(&b).contains(&after) {
                    let mut s = sent.lock().unwrap_or_else(|e| e.into_inner());
                    if !*s {
                        *s = true;
                        std::thread::sleep(delay);
                        let _ = Command::new("kill")
                            .args([format!("-{sig}"), pid.clone()])
                            .status_within(HELPER_LIMIT);
                    }
                }
            }
            b
        })
    };
    // A trigger that never appears must not hang the run: kill the child after 120 s.
    {
        let (sent, pid) = (sent.clone(), pid.clone());
        std::thread::spawn(move || {
            for _ in 0..1200 {
                std::thread::sleep(std::time::Duration::from_millis(100));
                if *sent.lock().unwrap_or_else(|e| e.into_inner()) {
                    return;
                }
            }
            let _ = Command::new("kill")
                .args(["-KILL", &pid])
                .status_within(HELPER_LIMIT);
        });
    }
    let out_t = reader(Box::new(child.stdout.take().expect("piped stdout")));
    let err_t = reader(Box::new(child.stderr.take().expect("piped stderr")));
    // A child that ignores the signal it was sent must not hang the run either. It is a
    // group leader (`run_case`'s spawn), so the kill reaches its children too.
    let status = wait_bounded(&mut child, limit, what, true)?;
    drop(stdin);
    let stdout = out_t.join().unwrap_or_default();
    let stderr = err_t.join().unwrap_or_default();
    if !*sent.lock().unwrap_or_else(|e| e.into_inner()) {
        return Err(format!(
            "signal: {after:?} never appeared:\n{}{}",
            String::from_utf8_lossy(&stdout),
            String::from_utf8_lossy(&stderr)
        ));
    }
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

/// `check_leftovers`: containers created since `before` (a `docker ps -aq --no-trunc`
/// listing) that mount something under `cwd`, and `tmp-<32 hex>` dirs under `cwd`. The
/// containers found are removed.
fn leftovers(before: &str, cwd: &Path) -> Result<Value, String> {
    let now = docker_cli(&["ps", "-aq", "--no-trunc"])?;
    let prefix = cwd.display().to_string();
    let mut containers = 0;
    for id in now.lines().filter(|l| !before.lines().any(|b| b == *l)) {
        let Ok(mounts) = docker_cli(&[
            "inspect",
            "--format",
            "{{range .Mounts}}{{.Source}}\n{{end}}",
            id,
        ]) else {
            continue; // removed meanwhile
        };
        if mounts.lines().any(|m| m.starts_with(&prefix)) {
            containers += 1;
            let _ = docker_cli(&["rm", "-f", id]);
        }
    }
    fn tmp_dirs(d: &Path, n: &mut usize) {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            if !e.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            let hex = name.strip_prefix("tmp-").unwrap_or("");
            if hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                *n += 1;
            }
            tmp_dirs(&e.path(), n);
        }
    }
    let mut dirs = 0;
    tmp_dirs(cwd, &mut dirs);
    Ok(json!({"containers": containers, "tmp_dirs": dirs}))
}

/// `image_files`: the files under `prefix` in `image` (absent image: `null`).
fn image_files(spec: &Value) -> Result<Value, String> {
    use sha2::{Digest, Sha256};
    let image = spec["image"].as_str().unwrap_or("");
    let prefix = spec["prefix"].as_str().unwrap_or("");
    if docker_cli(&["image", "inspect", "--format", "{{.Id}}", image]).is_err() {
        return Ok(Value::Null);
    }
    let id = docker_cli(&["create", image])?.trim().to_owned();
    let listing = (|| -> Result<Vec<String>, String> {
        let mut child = docker_cmd()
            .args(["export", &id])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("docker export: {e}"))?;
        let mut out = Vec::new();
        let mut a = tar::Archive::new(child.stdout.take().expect("piped stdout"));
        for e in a.entries().map_err(|e| e.to_string())? {
            let mut e = e.map_err(|e| e.to_string())?;
            let path = e
                .path()
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .into_owned();
            if !path.starts_with(prefix) {
                continue;
            }
            let ty = e.header().entry_type();
            let line = if ty.is_symlink() {
                let t = e
                    .link_name()
                    .ok()
                    .flatten()
                    .map(|l| l.to_string_lossy().into_owned());
                format!("{path} -> {}", t.unwrap_or_default())
            } else if ty.is_dir() {
                format!("{path} dir")
            } else {
                let mut h = Sha256::new();
                std::io::copy(&mut e, &mut h).map_err(|e| e.to_string())?;
                format!("{path} {}", hex::encode(h.finalize()))
            };
            out.push(line);
        }
        wait_bounded(&mut child, HELPER_LIMIT, "docker export", false)?;
        Ok(out)
    })();
    let _ = docker_cli(&["rm", "-f", &id]);
    let mut v = listing?;
    v.sort();
    Ok(json!(v))
}

/// Docker cases: every image in `images` is present (the harness never pulls), and nothing
/// in the args or the input names a real registry (a push from the host daemon, outside the
/// netns, must only ever reach the 127.0.0.1 `<REGISTRY>`).
fn docker_preflight(case: &Case) -> Result<(), String> {
    let real = names_aws_endpoint;
    if let Some(a) = case.args().iter().find(|a| real(a)) {
        return Err(format!(
            "{}: Docker case names a real registry ({a}); use <REGISTRY>",
            case.id
        ));
    }
    fn texts(d: &Path, out: &mut Vec<(PathBuf, String)>) {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                texts(&p, out);
            } else if let Ok(t) = std::fs::read_to_string(&p) {
                out.push((p, t));
            }
        }
    }
    let mut files = Vec::new();
    texts(&case.dir.join("input"), &mut files);
    if let Some((p, _)) = files.iter().find(|(_, t)| real(t)) {
        return Err(format!(
            "{}: Docker case input {} names a real registry; use <REGISTRY>",
            case.id,
            p.display()
        ));
    }
    if case
        .args()
        .first()
        .is_some_and(|c| c == "build" || c == "local")
        && case
            .args()
            .iter()
            .any(|a| a == "--use-container" || a == "invoke")
        && !case.args().iter().any(|a| a == "--skip-pull-image")
    {
        return Err(format!(
            "{}: a Docker case must pass --skip-pull-image (no registry pulls in tests)",
            case.id
        ));
    }
    for img in case.spec["images"].as_array().into_iter().flatten() {
        let img = img.as_str().unwrap_or("");
        if docker_cli(&["image", "inspect", "--format", "{{.Id}}", img]).is_err() {
            return Err(format!(
                "{}: image {img} is not present; pre-pull it (the harness never pulls)",
                case.id
            ));
        }
    }
    if case.finch() {
        finch_from_preflight(case, &files)?;
    }
    Ok(())
}

/// Review r11 m4: on Finch, BuildKit resolves `FROM` itself (finch-daemon `/build`, the
/// `finch build` CLI), past the no-pull proxy, and its base layers need not show in the image
/// listing the backstop compares. So every `FROM` a Finch case can build must be in its
/// `images` (which the preflight above found in Finch's store), or `scratch`: the case's
/// Dockerfiles, and the rapid overlay sam generates for a Zip function in `local` commands
/// (`FROM` the runtime's base image).
fn finch_from_preflight(case: &Case, files: &[(PathBuf, String)]) -> Result<(), String> {
    let listed: Vec<&str> = case.spec["images"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut froms = Vec::new();
    for (p, text) in files {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.starts_with("Dockerfile") {
            froms.extend(dockerfile_froms(text).map_err(|e| format!("{}: {e}", p.display()))?);
        }
    }
    let re = regex::Regex::new(r"(?m)^\s*Runtime:\s*([A-Za-z0-9.]+)").expect("static regex");
    if case.args().first().is_some_and(|c| c == "local") {
        for (_, text) in files.iter().filter(|(p, _)| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("template"))
        }) {
            let arch = if text.contains("arm64") {
                "arm64"
            } else {
                "x86_64"
            };
            for c in re.captures_iter(text) {
                froms.push(sam_local::runtime::zip_images(&c[1], arch).0);
            }
        }
    }
    match froms.iter().find(|f| !listed.contains(&f.as_str())) {
        Some(f) => Err(format!(
            "{}: Finch case builds FROM {f}, which is not in its `images` (BuildKit would resolve it from a registry)",
            case.id
        )),
        None => Ok(()),
    }
}

/// The external base images a Dockerfile's `FROM` lines name: not `scratch`, not an earlier
/// stage. A `FROM` with a variable cannot be checked and is an error.
fn dockerfile_froms(text: &str) -> Result<Vec<String>, String> {
    let mut stages: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for line in text.lines() {
        let mut words = line.split_whitespace();
        if !words.next().is_some_and(|w| w.eq_ignore_ascii_case("FROM")) {
            continue;
        }
        let rest: Vec<&str> = words.filter(|w| !w.starts_with("--")).collect();
        let Some(image) = rest.first() else {
            return Err(format!("FROM without an image: {line}"));
        };
        if image.contains('$') {
            return Err(format!("FROM with a variable cannot be checked: {line}"));
        }
        let lower = image.to_ascii_lowercase();
        if lower != "scratch" && !stages.contains(&lower) {
            out.push((*image).to_owned());
        }
        if rest.len() >= 3 && rest[1].eq_ignore_ascii_case("AS") {
            stages.push(rest[2].to_ascii_lowercase());
        }
    }
    Ok(out)
}

/// The rapid overlay tag sam builds on a base image: `repo:3.12-x86_64` -> `repo:3.12-rapid-x86_64`.
fn rapid_tag_of(image: &str) -> Option<String> {
    let (repo, tag) = image.rsplit_once(':')?;
    let (version, arch) = tag.rsplit_once('-')?;
    Some(format!("{repo}:{version}-rapid-{arch}"))
}

/// The real Finch daemon's socket (finch-daemon, Docker API).
pub const FINCH_SOCKET: &str = "/run/finch.sock";

thread_local! {
    /// The daemon this thread's [`docker_cmd`] talks to: Finch while a Finch case runs.
    static FINCH_DAEMON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// r16 timings: the phases of [`run_case`] whose wall time `m2 check` records per case
/// ([`take_phases`]). The rest of a case's time is the harness's own work (input copy, fakes,
/// normalization, comparison).
/// The side under test: sam-rs processes (`setup_args` and the case's own run, server
/// requests included) and Python sam's, from spawn to exit.
pub const PHASE_RS: &str = "rs";
pub const PHASE_PY: &str = "py";
/// [`docker_preflight`]: registry-name scan of the input and `docker image inspect` per image.
pub const PHASE_PREFLIGHT: &str = "preflight";
/// The two real-HOME snapshots ([`real_home_state`]).
pub const PHASE_HOME_GUARD: &str = "home_guard";
/// The pull backstop: `docker events` after the run, Finch image listings before and after.
pub const PHASE_PULL_GUARD: &str = "pull_guard";
/// Daemon setup and clean-up around the run: images, registry, proxy, emulator, leftover and
/// failed-build container sweeps, `image_files`.
pub const PHASE_DAEMON: &str = "daemon";
/// Review r16 F7: the wait for the `interrupt_after_ms` / `edit_on` threads after the run
/// (what is left of their delay, and their wait for the child they act on).
pub const PHASE_SIGNAL: &str = "signal";

thread_local! {
    /// Time per phase of the case this thread is running (one case per thread at a time).
    static PHASES: std::cell::RefCell<BTreeMap<&'static str, std::time::Duration>> =
        const { std::cell::RefCell::new(BTreeMap::new()) };
}

/// Adds the time from [`Phase::start`] to its drop to that phase of this thread's case.
pub struct Phase(&'static str, std::time::Instant);

impl Phase {
    pub fn start(name: &'static str) -> Self {
        Phase(name, std::time::Instant::now())
    }
}

impl Drop for Phase {
    fn drop(&mut self) {
        let d = self.1.elapsed();
        PHASES.with(|p| *p.borrow_mut().entry(self.0).or_default() += d);
    }
}

/// The phase times this thread recorded since the last call, cleared.
pub fn take_phases() -> BTreeMap<&'static str, std::time::Duration> {
    PHASES.with(|p| std::mem::take(&mut *p.borrow_mut()))
}

/// Pids of every sam-rs process this harness spawned (its containers are `sam-rs-<pid>-*`).
static RUST_PIDS: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

/// End-of-run leak check: the `sam-rs-<pid>-*` containers still on the daemon (Docker, or
/// Finch with `finch`) whose pid is one of the sam-rs processes this run spawned and that
/// were created at or after `since` (so an older container of a reused pid is not counted),
/// and on Docker this harness's own `sam-m2-emu-<pid>-<run id>-*` durable emulators.
/// They are listed, then removed; nothing else is touched. `Err` when the listing fails.
pub fn own_leaked_containers(
    since: std::time::SystemTime,
    finch: bool,
) -> Result<Vec<String>, String> {
    let _daemon = DaemonScope::enter(finch);
    let pids: std::collections::HashSet<u32> = RUST_PIDS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .copied()
        .collect();
    let since: chrono::DateTime<chrono::Utc> = since.into();
    let names = docker_cli(&[
        "ps",
        "-a",
        "--filter",
        "name=^/sam-rs-",
        "--format",
        "{{.Names}}",
    ])?;
    let mut leaked = Vec::new();
    for name in names.lines().map(str::trim) {
        let pid = name
            .strip_prefix("sam-rs-")
            .and_then(|r| r.split('-').next())
            .and_then(|p| p.parse::<u32>().ok());
        if !pid.is_some_and(|p| pids.contains(&p)) {
            continue;
        }
        let created = docker_cli(&["inspect", "--format", "{{.Created}}", name])?;
        let ours = chrono::DateTime::parse_from_rfc3339(created.trim()).is_ok_and(|c| c >= since);
        if ours {
            let state =
                docker_cli(&["inspect", "--format", "{{.State.Status}}", name]).unwrap_or_default();
            leaked.push(format!("{name} ({})", state.trim()));
            let _ = docker_cli(&["rm", "-f", name]);
        }
    }
    // Review r16 F3: and this harness's own durable emulators (Docker cases only).
    if !finch {
        leaked.extend(own_leaked_emulators()?);
    }
    Ok(leaked)
}

/// Review r13 m2: the image references in `refs` (`repo:tag` per line) that carry a
/// [`run_token`] of the process `pid` (`-m2run<pid>x<seq>`): this run's own images, and no
/// other process's (`-m2run<pid>x` never occurs inside a token of a different pid).
pub fn select_run_images(refs: &str, pid: u32) -> Vec<String> {
    let mine = regex::Regex::new(&format!(r"-m2run{pid}x\d")).expect("regex");
    refs.lines()
        .map(str::trim)
        .filter(|r| mine.is_match(r))
        .map(str::to_owned)
        .collect()
}

/// End-of-run leak check (mirrors [`own_leaked_containers`]): image tags on the daemon
/// (Docker, or Finch with `finch`) that still carry this process's run token. Every case
/// removes its own on the way out, so any left is a leak: listed, then removed; nothing
/// else is touched.
/// shortcut: tags of runs that died (another pid) are not swept: the tag names no host,
/// and a daemon socket may be shared by several hosts or pid namespaces, so a dead-looking
/// pid is not proof the run is gone. Sweep them by hand if one is ever killed mid-case.
pub fn own_leaked_images(finch: bool) -> Result<Vec<String>, String> {
    let _daemon = DaemonScope::enter(finch);
    let refs = docker_cli(&["images", "--format", "{{.Repository}}:{{.Tag}}"])?;
    let leaked = select_run_images(&refs, std::process::id());
    for r in &leaked {
        let _ = docker_cli(&["image", "rm", "-f", r]);
    }
    Ok(leaked)
}

/// Points [`docker_cmd`] at Finch for one case; restored on drop.
struct DaemonScope(bool);

impl DaemonScope {
    fn enter(finch: bool) -> Self {
        DaemonScope(FINCH_DAEMON.with(|f| f.replace(finch)))
    }
}

impl Drop for DaemonScope {
    fn drop(&mut self) {
        FINCH_DAEMON.with(|f| f.set(self.0));
    }
}

/// `docker` for the harness's own bookkeeping, on the current case's daemon (Docker, or
/// Finch through `-H unix:///run/finch.sock`: the Docker CLI speaks finch-daemon's API).
fn docker_cmd() -> Command {
    let mut c = Command::new("docker");
    if FINCH_DAEMON.with(std::cell::Cell::get) {
        c.args(["-H", &format!("unix://{FINCH_SOCKET}")]);
    }
    c
}

/// Every `repo:tag` (and dangling id) in Finch's image store.
fn finch_image_refs() -> Result<Vec<String>, String> {
    let _d = DaemonScope::enter(true);
    let out = docker_cli(&[
        "images",
        "-a",
        "--no-trunc",
        "--format",
        "{{.Repository}}:{{.Tag}} {{.ID}}",
    ])?;
    Ok(out
        .lines()
        .map(|l| match l.split_once(' ') {
            Some(("<none>:<none>", id)) => id.to_owned(),
            Some((r, _)) => r.to_owned(),
            None => l.to_owned(),
        })
        .collect())
}

/// Images a Finch case left in the store that it may not create: anything new but the case's
/// `cleanup_images`, the rapid overlay of one of its `images` (`repo:3.12-rapid-x86_64` for
/// `repo:3.12-x86_64`) and untagged build layers (a pull always stores the image under its
/// registry name).
fn finch_unexpected_images(case: &Case, before: &[String], after: &[String]) -> Vec<String> {
    let built: Vec<&str> = case.spec["cleanup_images"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let rapid: Vec<String> = case.spec["images"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(rapid_tag_of)
        .collect();
    after
        .iter()
        .filter(|r| !before.contains(r))
        .filter(|r| !(r.starts_with("sha256:") || built.contains(&r.as_str()) || rapid.contains(r)))
        .cloned()
        .collect()
}

/// `docker` CLI on the case's daemon (the harness's own container / image bookkeeping).
fn docker_cli(args: &[&str]) -> Result<String, String> {
    let out = docker_cmd()
        .args(args)
        .stdin(Stdio::null())
        .output_within(HELPER_LIMIT)
        .map_err(|e| format!("docker {}: {e}", args.join(" ")))?;
    if !out.status.success() {
        return Err(format!(
            "docker {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// `docker events` `--since` / `--until` value: Unix seconds with nanoseconds.
fn docker_time(t: std::time::SystemTime) -> String {
    let d = t.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    format!("{}.{:09}", d.as_secs(), d.subsec_nanos())
}

/// Images the daemon pulled in `[since, until]`, from its event log (read-only).
fn image_pulls_between(
    since: std::time::SystemTime,
    until: std::time::SystemTime,
) -> Result<Vec<String>, String> {
    let out = docker_cli(&[
        "events",
        "--filter",
        "type=image",
        "--filter",
        "event=pull",
        "--since",
        &docker_time(since),
        "--until",
        &docker_time(until),
        "--format",
        "{{.Actor.ID}}",
    ])?;
    Ok(out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect())
}

/// r13: this run's token (`-m2run<pid>x<seq>`), unique per `run_case` call and per harness
/// process, so two m2 runs on one daemon never name the same image. It fits a Docker tag and
/// a repository name (lowercase, `-` separated).
pub fn run_token() -> String {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("-m2run{}x{n}", std::process::id())
}

/// `case` with `<RUN>` replaced by `run` in every string of its spec (args, env,
/// `cleanup_images`, `build_images`, `image_files`, ...).
pub fn with_run_token(case: &Case, run: &str) -> Case {
    fn walk(v: &mut Value, run: &str) {
        match v {
            Value::String(s) if s.contains("<RUN>") => *s = s.replace("<RUN>", run),
            Value::Array(a) => a.iter_mut().for_each(|x| walk(x, run)),
            Value::Object(o) => o.values_mut().for_each(|x| walk(x, run)),
            _ => {}
        }
    }
    let mut c = case.clone();
    walk(&mut c.spec, run);
    c
}

/// `repo:tag` -> `repo<run>:tag` (the name a `load_images` archive's tag gets for one run).
pub fn run_image_name(fixed: &str, run: &str) -> String {
    match fixed.rsplit_once(':') {
        Some((repo, tag)) if !tag.contains('/') => format!("{repo}{run}:{tag}"),
        _ => format!("{fixed}{run}"),
    }
}

/// The image id and `RepoTags` a `docker save` archive's `manifest.json` names.
fn archive_image(path: &Path) -> Result<(String, Vec<String>), String> {
    let f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut ar = tar::Archive::new(f);
    for e in ar.entries().map_err(|e| e.to_string())? {
        let mut e = e.map_err(|e| e.to_string())?;
        if e.path().map_err(|e| e.to_string())?.as_os_str() != "manifest.json" {
            continue;
        }
        let m: Value = serde_json::from_reader(&mut e).map_err(|e| e.to_string())?;
        let config = m[0]["Config"].as_str().unwrap_or("");
        // `<hex>.json` (classic layout) or `blobs/sha256/<hex>` (OCI layout).
        let hex = config
            .rsplit('/')
            .next()
            .unwrap_or("")
            .trim_end_matches(".json");
        if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("{}: manifest Config {config:?}", path.display()));
        }
        let tags = m[0]["RepoTags"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t.as_str().map(str::to_owned))
            .collect();
        return Ok((format!("sha256:{hex}"), tags));
    }
    Err(format!("{}: no manifest.json", path.display()))
}

/// `load_images`: load the archive, tag its image (by id, so a concurrent run's untag never
/// races this one) as `repo<RUN>:tag` for each of its `repo:tag`, then drop the archive's
/// fixed tag. The case names (and `cleanup_images` lists) only the per-run names.
fn load_image_for_run(case: &Case, archive: &Path, run: &str) -> Result<(), String> {
    let (id, tags) = archive_image(archive)?;
    docker_cli(&["load", "-q", "-i", &archive.display().to_string()])?;
    let cleanup: Vec<&str> = case.spec["cleanup_images"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    for t in &tags {
        let name = run_image_name(t, run);
        if !cleanup.contains(&name.as_str()) {
            return Err(format!(
                "{}: load_images tag {t} must appear in cleanup_images as {}",
                case.id,
                run_image_name(t, "<RUN>")
            ));
        }
        docker_cli(&["tag", &id, &name])?;
        // Untag only (the image keeps this run's tag); another run may have dropped it first.
        let _ = docker_cli(&["image", "rm", t]);
    }
    Ok(())
}

/// Review r13 m1: the `cold_build_cache` lock for the daemon at `socket`. The guarded resource
/// is that daemon's layer cache, which every user and environment on the host shares, so the
/// path depends only on the daemon (Docker and Finch get separate locks), never on the
/// caller's environment (`XDG_RUNTIME_DIR`, `TMPDIR`, user): always under `/tmp`.
pub fn cold_build_lock_path(socket: &Path) -> PathBuf {
    use sha2::{Digest, Sha256};
    // `/var/run/docker.sock` and `/run/docker.sock` are one daemon.
    let socket = socket.canonicalize().unwrap_or_else(|_| socket.to_owned());
    let h = hex::encode(Sha256::digest(socket.as_os_str().as_encoded_bytes()));
    PathBuf::from(format!("/tmp/sam-rs-m2-cold-build-{}.lock", &h[..16]))
}

/// A host-wide exclusive lock on the file at `path`, held while the guard lives. The kernel
/// releases it when the holder dies (Ctrl-C, SIGKILL), so a crashed run never leaves it stuck.
/// shortcut: util-linux `flock(1)` holds it (std's `File::lock` is Rust 1.89, above the
/// MSRV); switch to `File::lock` once the MSRV reaches 1.89.
pub struct HostLock(std::process::Child);

impl HostLock {
    pub fn acquire(path: &Path) -> Result<Self, String> {
        use std::io::{BufRead, Read};
        let mut child = Command::new("flock")
            .args(["-x", "-w", "1800"])
            .arg(path)
            .args(["-c", "echo locked; exec cat >/dev/null"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("flock {}: {e}", path.display()))?;
        let mut line = String::new();
        let out = child.stdout.take().expect("piped stdout");
        let _ = std::io::BufReader::new(out).read_line(&mut line);
        if line.trim() != "locked" {
            // Review r13 n2: say why (timeout, permission, a missing `flock`), not just "30 min".
            let _ = child.kill();
            let status = child.wait();
            let mut err = String::new();
            if let Some(mut e) = child.stderr.take() {
                let _ = e.read_to_string(&mut err);
            }
            let status = status.map_or_else(|e| e.to_string(), |s| s.to_string());
            return Err(format!(
                "could not lock {} ({status}, waits at most 30 min): {}",
                path.display(),
                err.trim()
            ));
        }
        Ok(HostLock(child))
    }
}

impl Drop for HostLock {
    fn drop(&mut self) {
        // EOF on its stdin ends `cat`, which closes the locked fd.
        drop(self.0.stdin.take());
        let _ = wait_bounded(
            &mut self.0,
            std::time::Duration::from_secs(30),
            "flock",
            false,
        );
    }
}

/// Images a case creates; removed (with their untagged build parents) before and after.
struct ImageCleanup(Vec<String>);

impl ImageCleanup {
    fn remove(&self) {
        for i in &self.0 {
            assert!(
                i.starts_with("m2"),
                "cleanup_images entries must be m2 images: {i}"
            );
            let _ = docker_cli(&["image", "rm", "-f", i]);
        }
    }
}

impl Drop for ImageCleanup {
    fn drop(&mut self) {
        self.remove();
    }
}

/// A `registry:2` container published only on `127.0.0.1:<random port>`.
pub struct Registry {
    id: String,
    /// `127.0.0.1:<port>`.
    pub addr: String,
}

impl Registry {
    pub fn start() -> Result<Self, String> {
        let name = format!(
            "m2-registry-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        );
        let id = docker_cli(&[
            "run",
            "-d",
            "--name",
            &name,
            "--label",
            "m2-registry=1",
            "-p",
            "127.0.0.1:0:5000",
            // Never from Docker Hub: a missing image fails the case.
            "--pull",
            "never",
            "registry:2",
        ])?;
        let mut reg = Registry {
            id,
            addr: String::new(),
        };
        let port = docker_cli(&["port", &reg.id, "5000/tcp"])?;
        reg.addr = port
            .lines()
            .find(|l| l.starts_with("127.0.0.1:"))
            .ok_or_else(|| format!("registry not published on 127.0.0.1: {port}"))?
            .to_owned();
        for _ in 0..100 {
            if reg.get("/v2/").is_some() {
                return Ok(reg);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        Err(format!("registry {} did not come up", reg.addr))
    }

    /// A plain HTTP GET against the registry; the body on 200.
    fn get(&self, path: &str) -> Option<String> {
        use std::io::Read;
        let mut s = std::net::TcpStream::connect(&self.addr).ok()?;
        s.set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .ok()?;
        write!(
            s,
            "GET {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            self.addr
        )
        .ok()?;
        let mut buf = String::new();
        s.read_to_string(&mut buf).ok()?;
        let (head, body) = buf.split_once("\r\n\r\n")?;
        head.starts_with("HTTP/1.1 200").then(|| body.to_owned())
    }

    /// `repository:tag` of everything pushed, sorted.
    pub fn contents(&self) -> Vec<String> {
        let json_of = |p: &str| -> Value {
            self.get(p)
                .map(|b| {
                    // Chunked bodies: take the JSON object.
                    let start = b.find('{').unwrap_or(0);
                    let end = b.rfind('}').map(|e| e + 1).unwrap_or(b.len());
                    serde_json::from_str(&b[start..end]).unwrap_or(Value::Null)
                })
                .unwrap_or(Value::Null)
        };
        let mut out = Vec::new();
        let catalog = json_of("/v2/_catalog");
        for repo in catalog["repositories"].as_array().into_iter().flatten() {
            let repo = repo.as_str().unwrap_or("");
            let tags = json_of(&format!("/v2/{repo}/tags/list"));
            for t in tags["tags"].as_array().into_iter().flatten() {
                out.push(format!("{repo}:{}", t.as_str().unwrap_or("")));
            }
        }
        out.sort();
        out
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        // The local tags the push created (`<addr>/<repo>:<tag>`).
        if let Ok(list) = docker_cli(&["images", "--format", "{{.Repository}}:{{.Tag}}"]) {
            for i in list
                .lines()
                .filter(|l| l.starts_with(&format!("{}/", self.addr)))
            {
                let _ = docker_cli(&["image", "rm", "-f", i]);
            }
        }
        let _ = docker_cli(&["rm", "-f", "-v", &self.id]);
    }
}

/// Replaces `from` with `to` in every UTF-8 file under `dir`.
fn substitute_tree(dir: &Path, from: &str, to: &str) -> std::io::Result<()> {
    for e in std::fs::read_dir(dir)?.flatten() {
        let p = e.path();
        if e.file_type()?.is_dir() {
            substitute_tree(&p, from, to)?;
        } else if let Ok(text) = std::fs::read_to_string(&p) {
            if text.contains(from) {
                std::fs::write(&p, text.replace(from, to))?;
            }
        }
    }
    Ok(())
}

/// Docker cases only: what the daemon makes up per run. Image and container ids in the
/// classic builder's log (` ---> <id>`, `Running in <id>`, `Removed intermediate container
/// <id>`, `Successfully built <id>`),
/// `sha256:` digests, and the push progress: the per-layer lines of a `docker push` stream
/// (`<layer>: Preparing|Waiting|Pushing [...]|Pushed|Layer already exists|Mounted from`,
/// with their cursor escapes) collapse to one `<PUSH PROGRESS>` line, as their number and
/// order follow the daemon's upload timing.
pub fn normalize_docker(s: &str) -> String {
    let res = [
        (r"sha256:[0-9a-f]{64}", "sha256:<DIGEST>"),
        (r"(?m)^ ---> [0-9a-f]{12}$", " ---> <ID>"),
        (r" ---> Running in [0-9a-f]{12}", " ---> Running in <ID>"),
        (
            r"Successfully built [0-9a-f]{12}",
            "Successfully built <ID>",
        ),
        (
            r"Removed intermediate container [0-9a-f]{12}",
            "Removed intermediate container <ID>",
        ),
    ];
    // Push progress: the intermediate `Pushing [====>] <bytes>` / `Waiting` frames of a
    // layer (their number follows upload timing) are dropped; `Preparing`, `Pushed` and the
    // digest line stay.
    let mut s = regex::Regex::new(
        r"\n\x1b\[0A\x1b\[0G\x1b\[0K\r[0-9a-f]{12}: (?:Pushing|Waiting) [^\x1b]*(?:\x1b\[\d+[AB]\x1b\[0G)*",
    )
    .expect("static regex")
    .replace_all(s, "")
    .into_owned();
    for (re, to) in res {
        s = regex::Regex::new(re)
            .expect("static regex")
            .replace_all(&s, to)
            .into_owned();
    }
    sort_rie_logfmt(&drop_rie_teardown_lines(&s))
}

/// r14: the runtime's line when `docker rm -f` kills the RIE (PID 1) while the runtime
/// waits on `/next`. Whether the runtime gets to print it before its own SIGKILL is the
/// kernel's teardown race. With Docker, the daemon hands it to the attached log stream
/// before the removal returns (the r14 `docker attach` probe); Finch/nerdctl was not probed
/// separately, its cases are covered by the Finch m2 run. So upstream (its log thread reads
/// until the container is gone) and sam-rs each print it on some runs only. Dropped on both
/// sides, but only where that race puts it (review r14 m1):
/// - right after a `REPORT RequestId:` line or a blank line (a cold container removed after
///   its invoke: before or after the invoke's closing newline), or in the run of lines that
///   ends the stream (warm containers removed at shutdown). Position is judged against the
///   previous line kept, so two containers' lines in a row both qualify;
/// - at most once per `REPORT` line before it: only a runtime that finished an invoke waits
///   on `/next`, and each container's runtime prints the line at most once.
///
/// Anywhere else (mid-invoke, before any REPORT, more often than invokes ran) it stays and
/// compares. shortcut: a warm container replaced mid-run (upstream `_on_code_change`) would
/// print it after the reload message; no case covers that yet, add that anchor when one does.
fn drop_rie_teardown_lines(s: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(
            r"^\[ERROR\] \[\d+\] LAMBDA_RUNTIME Failed to get next invocation\. No Response from endpoint\n$",
        )
        .expect("static regex")
    });
    let lines: Vec<&str> = s.split_inclusive('\n').collect();
    // Where the trailing run of teardown lines starts.
    let tail = lines
        .iter()
        .rposition(|l| !re.is_match(l))
        .map_or(0, |i| i + 1);
    let mut out = String::with_capacity(s.len());
    let mut budget = 0usize;
    let mut prev: Option<&str> = None;
    for (i, l) in lines.iter().enumerate() {
        if budget > 0 && re.is_match(l) {
            let after_invoke =
                prev.is_some_and(|p| p == "\n" || p.starts_with("REPORT RequestId:"));
            if after_invoke || i >= tail {
                budget -= 1;
                continue;
            }
        }
        if l.starts_with("REPORT RequestId:") {
            budget += 1;
        }
        prev = Some(l);
        out.push_str(l);
    }
    out
}

/// RIE's `(rapid)` log lines end in logfmt `key=value` fields whose order varies between
/// runs (a Go map: `error=… InvokeID=…` or `InvokeID=… error=…`, review r11 m6). The trailing
/// run of fields is sorted by key, on both sides; the message before it stays as printed.
pub fn sort_rie_logfmt(s: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"(?m)^(.*\(rapid\)[^=\n]*?)((?: [A-Za-z_][A-Za-z0-9_]*=\S*)+)[ \t]*$")
            .expect("static regex")
    });
    re.replace_all(s, |c: &regex::Captures| {
        let mut fields: Vec<&str> = c[2].split(' ').filter(|f| !f.is_empty()).collect();
        fields.sort_by_key(|f| f.split_once('=').map_or(*f, |(k, _)| k));
        format!("{} {}", &c[1], fields.join(" "))
    })
    .into_owned()
}

/// Sort each run of consecutive lines that match `re` (an order upstream takes from a Python
/// `set`, which varies with the string hash seed between runs).
fn sort_line_runs(s: &str, re: &regex::Regex) -> String {
    let mut lines: Vec<&str> = s.split('\n').collect();
    let mut i = 0;
    while i < lines.len() {
        if re.is_match(lines[i]) {
            let start = i;
            while i < lines.len() && re.is_match(lines[i]) {
                i += 1;
            }
            lines[start..i].sort_unstable();
        } else {
            i += 1;
        }
    }
    lines.join("\n")
}

/// A pipe read to its end on a thread; the bytes so far are readable while it runs.
struct Captured(
    std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    std::thread::JoinHandle<()>,
);

impl Captured {
    fn join(self) -> Vec<u8> {
        let _ = self.1.join();
        std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// [`Captured::join`], or an error once `limit` passes with the pipe still open (a
    /// process the child started holds it); the reader thread is then left to end on its own.
    fn join_within(self, limit: std::time::Duration, what: &str) -> Result<Vec<u8>, String> {
        let end = std::time::Instant::now() + limit;
        while !self.1.is_finished() {
            if std::time::Instant::now() >= end {
                return Err(format!(
                    "{what}: output still open {} s after the process exited",
                    limit.as_secs()
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        Ok(self.join())
    }
}

/// r16 fix pass (fin2 wedge): how long a case's own command may run, `timeout_s` in
/// case.json. The slowest case on record takes 75 s (Rust side) and the longest scripted
/// delays (`sync --watch` cases) add up to about 330 s.
const CASE_LIMIT_DEFAULT_S: u64 = 900;

/// How long a helper child (the docker CLI, `kill`, `flock`) may run.
const HELPER_LIMIT: std::time::Duration = std::time::Duration::from_secs(600);

fn case_limit(case: &Case) -> std::time::Duration {
    std::time::Duration::from_secs(
        case.spec["timeout_s"]
            .as_u64()
            .unwrap_or(CASE_LIMIT_DEFAULT_S),
    )
}

/// r16 fix pass (fin2 wedge): wait for `child` at most `limit`. Past it the child is killed
/// (SIGKILL; its whole process group when `group`, i.e. it was spawned as a group leader),
/// reaped, and the result is an error naming `what`: a stuck child fails one case instead
/// of wedging the run.
pub fn wait_bounded(
    child: &mut std::process::Child,
    limit: std::time::Duration,
    what: &str,
    group: bool,
) -> Result<std::process::ExitStatus, String> {
    let end = std::time::Instant::now() + limit;
    loop {
        if let Some(s) = child.try_wait().map_err(|e| format!("{what}: wait: {e}"))? {
            return Ok(s);
        }
        let now = std::time::Instant::now();
        if now >= end {
            if group {
                // `kill(1)` with a negative pid: the group. The child itself is killed below
                // either way, so a failed spawn here still ends it.
                let _ = Command::new("kill")
                    .args(["-KILL", "--", &format!("-{}", child.id())])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "{what}: still running after {} s, killed (SIGKILL)",
                limit.as_secs()
            ));
        }
        std::thread::sleep((end - now).min(std::time::Duration::from_millis(20)));
    }
}

/// `Command::output` / `Command::status` with [`wait_bounded`]: a helper child that hangs
/// (a docker CLI call on a stuck daemon) is killed after `limit` and reported as
/// `ErrorKind::TimedOut`.
trait Bounded {
    fn output_within(
        &mut self,
        limit: std::time::Duration,
    ) -> std::io::Result<std::process::Output>;
    fn status_within(
        &mut self,
        limit: std::time::Duration,
    ) -> std::io::Result<std::process::ExitStatus>;
}

impl Bounded for Command {
    fn output_within(
        &mut self,
        limit: std::time::Duration,
    ) -> std::io::Result<std::process::Output> {
        let what = format!("{:?}", self.get_program());
        let mut child = self
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let out = capture(child.stdout.take().expect("piped stdout"));
        let err = capture(child.stderr.take().expect("piped stderr"));
        let timed_out = |e: String| std::io::Error::new(std::io::ErrorKind::TimedOut, e);
        let status = wait_bounded(&mut child, limit, &what, false).map_err(timed_out)?;
        let tail = std::time::Duration::from_secs(60);
        Ok(std::process::Output {
            status,
            stdout: out.join_within(tail, &what).map_err(timed_out)?,
            stderr: err.join_within(tail, &what).map_err(timed_out)?,
        })
    }

    fn status_within(
        &mut self,
        limit: std::time::Duration,
    ) -> std::io::Result<std::process::ExitStatus> {
        let what = format!("{:?}", self.get_program());
        let mut child = self.spawn()?;
        wait_bounded(&mut child, limit, &what, false)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::TimedOut, e))
    }
}

fn capture(mut r: impl std::io::Read + Send + 'static) -> Captured {
    let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let b = buf.clone();
    let h = std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        while let Ok(n) = r.read(&mut chunk) {
            if n == 0 {
                break;
            }
            b.lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(&chunk[..n]);
        }
    });
    Captured(buf, h)
}

/// What the harness knows about one container a failed build may have left.
#[derive(Debug, Clone)]
pub struct BuildContainer {
    /// Full id.
    pub id: String,
    /// `.Created` (RFC 3339).
    pub created: String,
    /// `.Config.Cmd` joined with spaces (`/bin/sh -c exit 3`).
    pub cmd: String,
    /// The daemon lists it under `ancestor=<the case's image>`.
    pub from_ancestor: bool,
}

/// r13 `failed_build_containers`: the containers this run's failed legacy build left, and
/// nothing else on the shared daemon. A container qualifies only if the run's own output
/// named it (` ---> Running in <12 hex>`), it was created inside `[since, until]`, it descends
/// from the case's image, and its command is the case's failing step.
pub fn select_failed_build_containers(
    output: &str,
    candidates: &[BuildContainer],
    since: chrono::DateTime<chrono::Utc>,
    until: chrono::DateTime<chrono::Utc>,
    cmd: &str,
) -> Vec<String> {
    let re = regex::Regex::new(r" ---> Running in ([0-9a-f]{12})\b").expect("regex");
    let named: Vec<&str> = re
        .captures_iter(output)
        .filter_map(|c| c.get(1).map(|m| m.as_str()))
        .collect();
    candidates
        .iter()
        .filter(|c| named.iter().any(|n| c.id.starts_with(n)))
        .filter(|c| c.from_ancestor && c.cmd == cmd)
        .filter(|c| {
            chrono::DateTime::parse_from_rfc3339(&c.created)
                .map(|t| t >= since && t <= until)
                .unwrap_or(false)
        })
        .map(|c| c.id.clone())
        .collect()
}

/// Remove what [`select_failed_build_containers`] picks for this run; the count removed.
fn remove_failed_build_containers(
    spec: &Value,
    output: &str,
    since: std::time::SystemTime,
    until: std::time::SystemTime,
) -> Result<usize, String> {
    let ancestor = spec["ancestor"].as_str().unwrap_or("");
    let cmd = spec["cmd"].as_str().unwrap_or("");
    if ancestor.is_empty() || cmd.is_empty() {
        return Err("failed_build_containers needs `ancestor` and `cmd`".into());
    }
    let re = regex::Regex::new(r" ---> Running in ([0-9a-f]{12})\b").expect("regex");
    let named: Vec<&str> = re
        .captures_iter(output)
        .filter_map(|c| c.get(1).map(|m| m.as_str()))
        .collect();
    if named.is_empty() {
        return Ok(0);
    }
    // Review r13 n4: one listing under the daemon's own descendant-of-image test, then one
    // inspect per container the output named (only those can be picked anyway).
    let listed = docker_cli(&[
        "ps",
        "-a",
        "--no-trunc",
        "--filter",
        &format!("ancestor={ancestor}"),
        "--format",
        "{{.ID}}",
    ])?;
    let mut candidates = Vec::new();
    for id in listed
        .lines()
        .map(str::trim)
        .filter(|id| named.iter().any(|n| id.starts_with(n)))
    {
        let facts = docker_cli(&[
            "inspect",
            "--format",
            "{{.Created}}\t{{join .Config.Cmd \" \"}}",
            id,
        ])?;
        let (created, c) = facts.split_once('\t').unwrap_or((&facts, ""));
        candidates.push(BuildContainer {
            id: id.to_owned(),
            created: created.to_owned(),
            cmd: c.to_owned(),
            from_ancestor: true,
        });
    }
    let ids = select_failed_build_containers(output, &candidates, since.into(), until.into(), cmd);
    for id in &ids {
        docker_cli(&["rm", id])?;
    }
    Ok(ids.len())
}

/// Count and force-remove the Docker containers (any state) with a mount under `root`.
fn remove_case_containers(root: &Path) -> usize {
    let ids = docker_cmd()
        .args(["ps", "-aq", "--no-trunc"])
        .output_within(HELPER_LIMIT)
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let root = root.to_string_lossy().into_owned();
    let mut left = Vec::new();
    for id in ids.split_whitespace() {
        let mounts = docker_cmd()
            .args([
                "inspect",
                "--format",
                "{{range .Mounts}}{{.Source}}\n{{end}}",
                id,
            ])
            .output_within(HELPER_LIMIT)
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        if mounts.lines().any(|m| m.starts_with(&root)) {
            left.push(id.to_owned());
        }
    }
    for id in &left {
        let _ = docker_cmd()
            .args(["rm", "-f", id])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status_within(HELPER_LIMIT);
    }
    left.len()
}

/// A Docker case's own durable emulator: a container name
/// (`sam-m2-emu-<pid>-<run id>-<case hash>`) and a free loopback port, given to both sides as
/// `DURABLE_EXECUTIONS_CONTAINER_NAME` / `DURABLE_EXECUTIONS_EMULATOR_PORT` (both honour them:
/// upstream `durable_functions_emulator_container.py:78,84`, `sam-local/src/durable/emulator.rs`),
/// so no case reuses another's (or another session's) `sam-durable-execution-emulator`. Dropping
/// it removes that one container, by its name only. Not used with a `durable` fake (external
/// emulator: no container). The shared `sam-durable-execution` network stays as it is.
///
/// The owner label lives in the name: the container is created by the side under test (Python
/// or sam-rs), and neither takes labels for it, so `<pid>-<run id>` (the harness's pid and its
/// kernel start time) is the only owner mark both sides carry. A SIGKILLed harness never runs
/// `Drop`; [`sweep_dead_emulators`] removes such containers on the next harness start.
struct CaseEmulator {
    name: String,
    port: u16,
}

impl CaseEmulator {
    fn for_case(case: &Case) -> Result<Option<Self>, String> {
        if !case.docker() || case.spec.get("durable").is_some() {
            return Ok(None);
        }
        static SWEEP: std::sync::Once = std::sync::Once::new();
        SWEEP.call_once(|| {
            for name in sweep_dead_emulators() {
                eprintln!("m2: removed leaked emulator {name} (its harness is gone)");
            }
        });
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        case.id.hash(&mut h);
        let pid = std::process::id();
        let run = proc_start_time(pid).ok_or("no start time in /proc/self/stat")?;
        let emu = CaseEmulator {
            name: emulator_name(pid, &run, h.finish()),
            port: free_port().map_err(|e| format!("free port: {e}"))?,
        };
        emu.remove()?;
        Ok(Some(emu))
    }

    fn apply(&self, cmd: &mut Command) {
        cmd.env("DURABLE_EXECUTIONS_CONTAINER_NAME", &self.name);
        cmd.env("DURABLE_EXECUTIONS_EMULATOR_PORT", self.port.to_string());
    }

    /// The per-run port and name read the same on every run.
    fn normalize(&self, s: &str) -> String {
        let mut s = s.to_owned();
        for host in ["localhost", "127.0.0.1"] {
            s = s.replace(
                &format!("{host}:{}", self.port),
                &format!("{host}:<EMULATOR>"),
            );
        }
        s.replace(&self.name, "<EMULATOR_NAME>")
    }

    /// Review r16 F3: removed and confirmed gone, or an error naming why.
    fn remove(&self) -> Result<(), String> {
        remove_container_until_gone(
            &self.name,
            &|args| {
                let out = Command::new("docker")
                    .args(args)
                    .stdin(Stdio::null())
                    .output_within(HELPER_LIMIT)
                    .map_err(|e| format!("docker {}: {e}", args.join(" ")))?;
                if out.status.success() {
                    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
                } else {
                    Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
                }
            },
            std::time::Duration::from_secs(1),
        )
    }

    /// Remove the emulator at the end of the case; an error fails the case.
    fn close(self) -> Result<(), String> {
        let r = self.remove();
        std::mem::forget(self);
        r
    }
}

impl Drop for CaseEmulator {
    /// An early return out of the case: removed, and a failure printed.
    fn drop(&mut self) {
        if let Err(e) = self.remove() {
            eprintln!("m2: emulator {}: {e}", self.name);
        }
    }
}

/// Review r16 F3: `docker rm -f -v <name>` through `cli` (`Ok(stdout)` or `Err(stderr)`), then
/// a check that no container of that exact name is left; once more after `pause` when the rm
/// failed or the container is still there (a create the daemon was still landing). An absent
/// container is success. `Err` names the last rm error or the container still present.
pub fn remove_container_until_gone(
    name: &str,
    cli: &dyn Fn(&[&str]) -> Result<String, String>,
    pause: std::time::Duration,
) -> Result<(), String> {
    let filter = format!("name=^/{name}$");
    let mut why = String::new();
    for attempt in 0..2 {
        if attempt > 0 {
            std::thread::sleep(pause);
        }
        let rm = match cli(&["rm", "-f", "-v", name]) {
            Err(e) if !e.contains("No such container") => Some(e),
            _ => None,
        };
        match cli(&["ps", "-aq", "--filter", &filter]) {
            Ok(ids) if ids.trim().is_empty() && rm.is_none() => return Ok(()),
            Ok(ids) if ids.trim().is_empty() => {
                why = format!("docker rm -f -v {name}: {}", rm.unwrap_or_default());
            }
            Ok(ids) => {
                why = format!(
                    "container {name} ({}) still exists after docker rm -f -v{}",
                    ids.trim(),
                    rm.map(|e| format!(": {e}")).unwrap_or_default()
                );
            }
            Err(e) => why = format!("docker ps --filter {filter}: {e}"),
        }
    }
    Err(why)
}

/// Review r16 F3: the end-of-run leak check for this harness's own durable emulators
/// (`sam-m2-emu-<pid>-<run id>-*`; every case removes its own on the way out, so any left is
/// a leak). Each is listed with its state, then removed.
fn own_leaked_emulators() -> Result<Vec<String>, String> {
    let pid = std::process::id();
    let run = proc_start_time(pid).ok_or("no start time in /proc/self/stat")?;
    let names = Command::new("docker")
        .args([
            "ps",
            "-a",
            "--filter",
            &format!("name=^/{EMU_PREFIX}{pid}-{run}-"),
        ])
        .args(["--format", "{{.Names}} ({{.State}})"])
        .stdin(Stdio::null())
        .output_within(HELPER_LIMIT)
        .map_err(|e| format!("docker ps: {e}"))?;
    if !names.status.success() {
        return Err(format!(
            "docker ps: {}",
            String::from_utf8_lossy(&names.stderr).trim()
        ));
    }
    let mut leaked = Vec::new();
    for line in String::from_utf8_lossy(&names.stdout).lines() {
        let name = line.split_whitespace().next().unwrap_or("");
        if emulator_owner(name).is_none() {
            continue;
        }
        let emu = CaseEmulator {
            name: name.to_owned(),
            port: 0,
        };
        match emu.close() {
            Ok(()) => leaked.push(format!("{line} [durable emulator]")),
            Err(e) => leaked.push(format!("{line} [durable emulator; not removed: {e}]")),
        }
    }
    Ok(leaked)
}

const EMU_PREFIX: &str = "sam-m2-emu-";
/// The prefix of the containers the sweep's own tests plant. It is not a substring of
/// [`EMU_PREFIX`]'s `name=` filter and never parses as an [`emulator_owner`], so a concurrent
/// production sweep (another thread of the same test binary running an M2 case, or another
/// harness on the shared daemon) cannot remove a test's planted "dead" emulator first.
pub const EMU_TEST_PREFIX: &str = "sam-m2-emutest-";

/// r16 fix pass: [`EMU_TEST_PREFIX`] narrowed to the test process `pid`
/// (`sam-m2-emutest-<pid>x-`). The sweep test plants a "dead" emulator (owned by a pid that
/// has exited) and sweeps its prefix; under the shared prefix, the same test running in
/// another process at the same time (another worktree's gate on the shared daemon) swept it
/// first. Neither the `name=` filter nor [`emulator_owner_in`] of one process's prefix matches
/// another's names.
pub fn emu_test_prefix_for(pid: u32) -> String {
    format!("{EMU_TEST_PREFIX}{pid}x-")
}

/// [`emu_test_prefix_for`] this process.
pub fn emu_test_prefix() -> String {
    emu_test_prefix_for(std::process::id())
}

/// `sam-m2-emu-<pid>-<run id>-<hash>`: the per-case emulator name owned by harness `pid`
/// started at `run` (its `/proc/<pid>/stat` start time).
pub fn emulator_name(pid: u32, run: &str, hash: u64) -> String {
    emulator_name_in(EMU_PREFIX, pid, run, hash)
}

/// [`emulator_name`] under another prefix ([`EMU_TEST_PREFIX`] in the sweep's tests).
pub fn emulator_name_in(prefix: &str, pid: u32, run: &str, hash: u64) -> String {
    format!("{prefix}{pid}-{run}-{hash:016x}")
}

/// The owner `(pid, run id)` of an [`emulator_name`]; `None` for any other name (including
/// the older `sam-m2-emu-<pid>-<hash>` form, which carries no run id).
pub fn emulator_owner(name: &str) -> Option<(u32, String)> {
    emulator_owner_in(EMU_PREFIX, name)
}

/// [`emulator_owner`] for names under `prefix`.
pub fn emulator_owner_in(prefix: &str, name: &str) -> Option<(u32, String)> {
    let mut parts = name.strip_prefix(prefix)?.split('-');
    let (pid, run, hash) = (parts.next()?, parts.next()?, parts.next()?);
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let ok = parts.next().is_none()
        && digits(pid)
        && digits(run)
        && hash.len() == 16
        && hash.bytes().all(|b| b.is_ascii_hexdigit());
    if !ok {
        return None;
    }
    Some((pid.parse().ok()?, run.to_owned()))
}

/// Field 22 of `/proc/<pid>/stat` (start time in clock ticks since boot): with the pid it
/// names one process for the life of the host, so a reused pid does not look like the owner.
pub fn proc_start_time(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // `comm` (field 2) may hold spaces and parens: fields after it follow the last `)`.
    let rest = stat.rsplit_once(')')?.1;
    rest.split_whitespace().nth(19).map(str::to_owned)
}

/// Whether the harness that owns an emulator is still running.
/// shortcut: a pid hidden by `hidepid` reads as gone; upgrade to `kill(pid, 0)` (EPERM = alive)
/// if the harness ever runs beside other users' harnesses on such a host.
pub fn owner_alive(pid: u32, run: &str) -> bool {
    proc_start_time(pid).as_deref() == Some(run)
}

/// Remove the `sam-m2-emu-<pid>-<run id>-*` containers whose harness is gone (a SIGKILL skips
/// `Drop`). Containers of live harnesses and every other name are left alone. Returns the
/// removed names.
pub fn sweep_dead_emulators() -> Vec<String> {
    sweep_dead_emulators_in(EMU_PREFIX)
}

/// [`sweep_dead_emulators`] over the names under `prefix` only.
pub fn sweep_dead_emulators_in(prefix: &str) -> Vec<String> {
    let names = Command::new("docker")
        .args(["ps", "-a", "--filter", &format!("name={prefix}")])
        .args(["--format", "{{.Names}}"])
        .stderr(Stdio::null())
        .output_within(HELPER_LIMIT)
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let mut removed = Vec::new();
    for name in names.lines().map(str::trim) {
        let Some((pid, run)) = emulator_owner_in(prefix, name) else {
            continue;
        };
        if owner_alive(pid, &run) {
            continue;
        }
        let ok = Command::new("docker")
            .args(["rm", "-f", "-v", name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status_within(HELPER_LIMIT)
            .is_ok_and(|s| s.success());
        if ok {
            removed.push(name.to_owned());
        }
    }
    removed
}

/// The lowest port of the kernel's ephemeral range (`ip_local_port_range`), from which every
/// `bind(0)` on the host draws, Docker's own host-port picks included.
pub fn ephemeral_low() -> u16 {
    std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse().ok())
        .unwrap_or(32768)
}

/// A free 127.0.0.1 port for a program to bind later (sam's `--port`, `--debug-port`, the
/// durable emulator port), chosen BELOW the ephemeral range: a `bind(0)` port is the next one
/// the kernel or Docker hands out, so a container created meanwhile could take it before the
/// program binds it. Here only another harness's pick can collide, and the start is per
/// process. Falls back to `bind(0)` when the range starts too low.
///
/// r16: a port is handed out once per harness process ([`HANDED_OUT`]): with cases running
/// side by side (`M2_JOBS`), two cases' picks would otherwise both find the port free before
/// either program binds it.
pub fn free_port() -> std::io::Result<u16> {
    const LOW: u32 = 10_000;
    let mut handed = HANDED_OUT.lock().unwrap_or_else(|e| e.into_inner());
    let high = u32::from(ephemeral_low());
    if high > LOW + 100 {
        let span = high - LOW;
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos())
            ^ std::process::id().wrapping_mul(2_654_435_761);
        for i in 0..512u32 {
            let p = LOW + (seed.wrapping_add(i.wrapping_mul(7919)) % span);
            let p = p as u16;
            if !handed.contains(&p) && std::net::TcpListener::bind(("127.0.0.1", p)).is_ok() {
                handed.insert(p);
                return Ok(p);
            }
        }
    }
    loop {
        let p = std::net::TcpListener::bind(("127.0.0.1", 0))?
            .local_addr()?
            .port();
        if handed.insert(p) {
            return Ok(p);
        }
    }
}

/// Every port [`free_port`] handed out in this process.
static HANDED_OUT: std::sync::Mutex<std::collections::BTreeSet<u16>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// Wait for the server's port, send the case's requests, then SIGINT the server. A server
/// that exits before its port opens yields an empty list (its stderr says why).
///
/// Signal tests: `server.signal` (`"INT"` default, or `"TERM"`) is the signal sent.
/// `server.signal_on_stderr`: send it once stderr contains this text (with no requests the
/// port is not awaited: EAGER warm-up). `server.signal_after_ms`: wait this long more (after
/// that text, or after the requests went out). With either key the requests run on a thread
/// and their responses are not recorded (a signal while an invoke is in flight).
fn drive_server(
    child: &mut std::process::Child,
    client: &Client,
    server: &Value,
    stderr: &std::sync::Mutex<Vec<u8>>,
    sigkilled: &mut bool,
) -> Result<Vec<Value>, String> {
    use std::net::TcpStream;
    use std::time::{Duration, Instant};
    let port = client.port;
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let timeout = Duration::from_secs(server["ready_timeout"].as_u64().unwrap_or(120));
    let sig = format!("-{}", server["signal"].as_str().unwrap_or("INT"));
    let start = Instant::now();
    let mut up = false;
    let on_stderr = server["signal_on_stderr"].as_str();
    let requests = server["requests"].as_array().cloned().unwrap_or_default();
    // Without requests, `signal_on_stderr` does not wait for the port (EAGER warm-up runs
    // before the server listens).
    let wait_port = on_stderr.is_none() || !requests.is_empty();
    while wait_port && start.elapsed() < timeout {
        if child.try_wait().map_err(|e| e.to_string())?.is_some() {
            return Ok(Vec::new());
        }
        if TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok() {
            up = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let mut out = Vec::new();
    let ignore: Vec<String> = server["ignore_headers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_ascii_lowercase))
        .chain(["date".to_owned(), "server".to_owned()])
        .collect();
    let signal_after = server["signal_after_ms"].as_u64();
    let request_timeout = server["request_timeout"].as_u64().unwrap_or(120);
    let mut background = None;
    // r16 fix pass (fin2 wedge): a request that fails still stops the server below. It used
    // to return at once with the server running, and the caller's wait never ended.
    let mut failed: Option<String> = None;
    if up {
        // Let the server finish its startup banner before the first request.
        std::thread::sleep(Duration::from_millis(500));
        if signal_after.is_some() || on_stderr.is_some() {
            let ign = ignore.clone();
            let reqs = requests.clone();
            let client = client.clone();
            background = Some(std::thread::spawn(move || {
                for r in &reqs {
                    let _ = client.step(r, request_timeout, &ign);
                }
            }));
        } else {
            // `<DURABLE_ARN>` in a request's path (percent-encoded) or body (as is) is the
            // `X-Amz-Durable-Execution-Arn` of the latest response that had one.
            let mut arn: Option<String> = None;
            for r in &requests {
                let mut r = r.clone();
                if let Some(a) = &arn {
                    if let Some(p) = r["path"].as_str() {
                        r["path"] = json!(p.replace("<DURABLE_ARN>", &percent_encode(a)));
                    }
                    if let Some(b) = r["body"].as_str() {
                        r["body"] = json!(b.replace("<DURABLE_ARN>", a));
                    }
                }
                match client.step(&r, request_timeout, &ignore) {
                    Ok(Some(resp)) => {
                        if let Some(a) = resp["headers"]["x-amz-durable-execution-arn"].as_str() {
                            arn = Some(a.to_owned());
                        }
                        out.push(resp);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        failed = Some(e);
                        break;
                    }
                }
            }
        }
    }
    if let (Some(text), None) = (on_stderr, &failed) {
        while start.elapsed() < timeout {
            if child.try_wait().map_err(|e| e.to_string())?.is_some() {
                return Ok(out);
            }
            let seen = String::from_utf8_lossy(&stderr.lock().unwrap_or_else(|e| e.into_inner()))
                .contains(text);
            if seen {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    if let Some(ms) = signal_after.filter(|_| (on_stderr.is_some() || up) && failed.is_none()) {
        std::thread::sleep(Duration::from_millis(ms));
    }
    if let Err(e) = Command::new("kill")
        .args([sig.as_str(), &child.id().to_string()])
        .status_within(HELPER_LIMIT)
    {
        // The SIGKILL below still ends the server; say why it got no signal first.
        failed.get_or_insert(format!("kill {sig}: {e}"));
    }
    let stop = Instant::now();
    let mut exited = false;
    while stop.elapsed() < Duration::from_secs(30) {
        if child.try_wait().map_err(|e| e.to_string())?.is_some() {
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if !exited {
        *sigkilled = true;
        // Its whole process group (`run_case` spawns it as the leader), then the child.
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", child.id())])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status_within(HELPER_LIMIT);
        let _ = child.kill();
    }
    if let Some(h) = background {
        let _ = h.join();
    }
    match failed {
        Some(e) => Err(e),
        None => Ok(out),
    }
}

/// Every byte but RFC 3986 unreserved ones as `%XX` (a path segment).
fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// How the harness reaches a case's server: its port, HTTPS trust (`server.tls`) and the
/// work dir (for `write_file` steps).
#[derive(Clone)]
struct Client {
    port: u16,
    tls: Option<std::sync::Arc<rustls::ClientConfig>>,
    cwd: PathBuf,
}

impl Client {
    /// One `server.requests` entry: a request (its parsed response) or a `write_file` step.
    fn step(&self, r: &Value, timeout: u64, ignore: &[String]) -> Result<Option<Value>, String> {
        if let Some(path) = r["write_file"].as_str() {
            let content = r["content"].as_str().unwrap_or("");
            std::fs::write(self.cwd.join(path), content).map_err(|e| format!("{path}: {e}"))?;
            let ms = r["wait_ms"].as_u64().unwrap_or(0);
            std::thread::sleep(std::time::Duration::from_millis(ms));
            return Ok(None);
        }
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], self.port));
        let raw = request_text(self.port, r);
        let mut s = std::net::TcpStream::connect(addr).map_err(|e| format!("connect: {e}"))?;
        s.set_read_timeout(Some(std::time::Duration::from_secs(timeout)))
            .ok();
        let resp = match &self.tls {
            None => exchange(&mut s, &raw)?,
            Some(cfg) => https_exchange(cfg, s, &raw)?,
        };
        Ok(Some(parse_response(&resp, ignore)))
    }
}

/// A fresh self-signed certificate for `127.0.0.1`/`localhost` at `ssl/cert.pem` and
/// `ssl/key.pem` under `cwd`; the client config that trusts only it.
fn write_tls_cert(cwd: &Path) -> Result<std::sync::Arc<rustls::ClientConfig>, String> {
    let ck = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into(), "localhost".into()])
        .map_err(|e| e.to_string())?;
    let dir = cwd.join("ssl");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::fs::write(dir.join("cert.pem"), ck.cert.pem()).map_err(|e| e.to_string())?;
    std::fs::write(dir.join("key.pem"), ck.signing_key.serialize_pem())
        .map_err(|e| e.to_string())?;
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(ck.cert.der().clone())
        .map_err(|e| e.to_string())?;
    let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(std::sync::Arc::new(cfg))
}

/// [`exchange`] over TLS (server name `127.0.0.1`).
fn https_exchange(
    cfg: &std::sync::Arc<rustls::ClientConfig>,
    tcp: std::net::TcpStream,
    raw: &[u8],
) -> Result<Vec<u8>, String> {
    let name = rustls_pki_types::ServerName::try_from("127.0.0.1").map_err(|e| e.to_string())?;
    let conn = rustls::ClientConnection::new(cfg.clone(), name).map_err(|e| e.to_string())?;
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    exchange(&mut tls, raw)
}

/// Write the request, read the response until the server closes.
fn exchange<S: std::io::Read + std::io::Write>(s: &mut S, raw: &[u8]) -> Result<Vec<u8>, String> {
    s.write_all(raw).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    Ok(out)
}

/// One HTTP/1.1 request (`Connection: close`) as sent.
fn request_text(port: u16, r: &Value) -> Vec<u8> {
    let method = r["method"].as_str().unwrap_or("GET");
    let path = r["path"].as_str().unwrap_or("/");
    let body = r["body"].as_str().unwrap_or("");
    let mut req =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    for (k, v) in r["headers"].as_object().into_iter().flatten() {
        req.push_str(&format!("{k}: {}\r\n", v.as_str().unwrap_or("")));
    }
    if !body.is_empty() || matches!(method, "POST" | "PUT" | "PATCH") {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    req.push_str(body);
    req.into_bytes()
}

fn parse_response(raw: &[u8], ignore: &[String]) -> Value {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(raw.len());
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut body = raw.get(split + 4..).unwrap_or(&[]).to_vec();
    let mut lines = head.split("\r\n");
    let status: u64 = lines
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let mut headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    if headers
        .iter()
        .any(|(k, v)| k == "transfer-encoding" && v.eq_ignore_ascii_case("chunked"))
    {
        body = dechunk(&body);
        headers.retain(|(k, _)| k != "transfer-encoding");
        headers.push(("content-length".into(), body.len().to_string()));
    }
    headers.retain(|(k, _)| !ignore.contains(k));
    headers.sort();
    let mut h = Map::new();
    for (k, v) in headers {
        match h.get_mut(&k) {
            Some(Value::String(prev)) => {
                *prev = format!("{prev}\n{v}");
            }
            _ => {
                h.insert(k, Value::String(v));
            }
        }
    }
    json!({"status": status, "headers": h, "body": String::from_utf8_lossy(&body)})
}

fn dechunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(i) = b.windows(2).position(|w| w == b"\r\n") {
        let n = usize::from_str_radix(String::from_utf8_lossy(&b[..i]).trim(), 16).unwrap_or(0);
        if n == 0 {
            break;
        }
        let start = i + 2;
        out.extend_from_slice(&b[start..(start + n).min(b.len())]);
        b = b.get(start + n + 2..).unwrap_or(&[]);
    }
    out
}

/// What the real-HOME guard watches in the harness's own `$HOME` (both sides run with a temp
/// HOME, `__SAM_CLI_APP_DIR` and TMPDIR, so a run that touches any of it escaped):
/// - the entry names directly in `$HOME` (an added or removed entry);
/// - every entry, with size and mtime, under the top-level names sam (or cookiecutter, or
///   the AWS SDKs) can write: `.aws-sam*`, `.cookiecutter*` (`.cookiecutters`,
///   `.cookiecutter_replay`) and `samconfig*`;
/// - `~/.aws`, `~/.aws/config` and `~/.aws/credentials`: size and mtime only (stat'ed,
///   never listed or read).
///
/// Only stat'ed and listed, never read. Nothing below other top-level dirs is watched:
/// `~/.kiro/crew` is the crew's own (write probes, SQLite journals, `session_*` files)
/// and changed under every run. shortcut: a write deeper in an unwatched dir is not
/// caught; upgrade to a mount-namespace read-only HOME if a probe ever needs that.
///
/// A stat or listing that fails other than with `NotFound` (EACCES, ENOSYS, ...) is
/// recorded as `<error ...>` under the path (a listing under `<path> (read_dir)`), never
/// as "absent": [`real_home_changes`] then reports an environment error instead of a tree
/// that "went" (review r14 m2). Listing `$HOME` itself fails on any error, `NotFound`
/// included.
fn real_home_state() -> BTreeMap<String, String> {
    real_home_state_at(&PathBuf::from(std::env::var_os("HOME").unwrap_or_default()))
}

/// The `<error ...>` value [`real_home_state_at`] records for a failed stat or listing.
fn home_state_error(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(n) => format!("<error {:?} (os error {n})>", e.kind()),
        None => format!("<error {:?}>", e.kind()),
    }
}

fn real_home_state_at(home: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    /// `None`: the path does not exist. `Some((None, error))`: it could not be stat'ed.
    fn stat(p: &Path) -> Option<(Option<std::fs::Metadata>, String)> {
        let m = match std::fs::symlink_metadata(p) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => return Some((None, home_state_error(&e))),
        };
        let mtime = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|t| t.as_nanos())
            .unwrap_or(0);
        let v = format!("{} {mtime}", m.len());
        Some((Some(m), v))
    }
    fn walk(d: &Path, out: &mut BTreeMap<String, String>) {
        let Some((m, v)) = stat(d) else { return };
        out.insert(d.display().to_string(), v);
        if m.is_some_and(|m| m.is_dir()) {
            let listing = format!("{} (read_dir)", d.display());
            match std::fs::read_dir(d) {
                Ok(rd) => {
                    for e in rd {
                        match e {
                            Ok(e) => walk(&e.path(), out),
                            Err(e) => {
                                out.insert(listing.clone(), home_state_error(&e));
                            }
                        }
                    }
                }
                // Removed between its parent's listing and this one: it went.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    out.insert(listing, home_state_error(&e));
                }
            }
        }
    }
    let mut names = Vec::new();
    match std::fs::read_dir(home) {
        Ok(rd) => {
            for e in rd {
                match e {
                    Ok(e) => names.push(e.file_name().to_string_lossy().into_owned()),
                    Err(e) => {
                        out.insert(
                            format!("{} (read_dir)", home.display()),
                            home_state_error(&e),
                        );
                    }
                }
            }
        }
        Err(e) => {
            out.insert(
                format!("{} (read_dir)", home.display()),
                home_state_error(&e),
            );
        }
    }
    for n in names.iter().filter(|n| !foreign_home_entry(n)) {
        out.insert(home.join(n).display().to_string(), String::new());
        if n.starts_with(".aws-sam") || n.starts_with(".cookiecutter") || n.starts_with("samconfig")
        {
            walk(&home.join(n), &mut out);
        }
    }
    for p in [".aws", ".aws/config", ".aws/credentials"] {
        let p = home.join(p);
        if let Some((_, v)) = stat(&p) {
            out.insert(format!("{} (stat)", p.display()), v);
        }
    }
    out
}

/// r16 fix pass: top-level HOME entries that another program on the host creates and removes
/// on its own while a case runs (Claude Code's config lock and its temp file before the
/// rename), so their coming and going says nothing about the case: a per-commit gate failed
/// on `~/.claude.json.lock went`. Exact names only; every other top-level entry is watched.
fn foreign_home_entry(name: &str) -> bool {
    name == ".claude.json.lock"
        || name
            .strip_prefix(".claude.json.tmp.")
            .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
}

/// Paths the guard could not stat or list, before or after the case (`<error ...>`
/// values). Non-empty means the environment failed, not that the run escaped its sandbox.
fn real_home_errors(
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut out = Vec::new();
    for (when, state) in [("before", before), ("after", after)] {
        for (k, v) in state {
            if v.starts_with("<error ") {
                out.push(format!("{k}: {v} ({when} the case)"));
            }
        }
    }
    out
}

/// The guard's verdict: every watched path that appeared, went or changed. Only
/// meaningful when [`real_home_errors`] is empty.
fn real_home_changes(
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut out = Vec::new();
    for (k, v) in after {
        match before.get(k) {
            None => out.push(format!("{k} appeared")),
            Some(b) if b != v => out.push(format!("{k} changed")),
            _ => {}
        }
    }
    for k in before.keys() {
        if !after.contains_key(k) {
            out.push(format!("{k} went"));
        }
    }
    out
}

/// r13: this run's [`run_token`] removed, so outputs read as if the case named its images
/// without it.
pub fn strip_run(s: &str, run: &str) -> String {
    if run.is_empty() {
        return s.to_owned();
    }
    s.replace(run, "")
}

pub fn normalize(s: &str, root: &Path, endpoint: Option<&str>, run: &str) -> String {
    // The run token first, before any other rule can see it.
    let s = strip_run(s, run);
    let mut s = s.replace(&root.join("case").display().to_string(), "<CASE>");
    s = s.replace(&root.display().to_string(), "<ROOT>");
    if let Some(e) = endpoint {
        s = s.replace(e, "<FAKE>");
    }
    // Python `tempfile.NamedTemporaryFile()` names (`sam sync`'s packaged template), under
    // the case's own TMPDIR (`<ROOT>/tmp`, set by `run_case`) or the harness's.
    let tmp = std::env::temp_dir().display().to_string();
    let tmp_re = format!(
        r"(<ROOT>/tmp|{})/tmp[A-Za-z0-9_]{{8}}\b",
        regex::escape(tmp.trim_end_matches('/'))
    );
    s = regex::Regex::new(&tmp_re)
        .expect("temp dir regex")
        .replace_all(&s, "<TMPDIR>/tmp<RAND>")
        .into_owned();
    let res = [
        (r"samcli-deploy\d+", "samcli-deploy<TS>"),
        // Build graph keys and `.aws-sam/deps/<uuid>` (uuid4 upstream).
        (
            r"[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}",
            "<UUID>",
        ),
        // Docker container ids, and the pull progress dots (one per pull status line).
        (r"SAM_CONTAINER_ID: [0-9a-f]{64}", "SAM_CONTAINER_ID: <ID>"),
        (r"(container image)\.+", "${1}<DOTS>"),
        (
            r"\S*getpass\.py:\d+: GetPassWarning: Can not control echo on the terminal\.\n  passwd = fallback_getpass\(prompt, stream\)\n",
            "",
        ),
    ];
    for (re, to) in res {
        s = regex::Regex::new(re)
            .expect("static regex")
            .replace_all(&s, to)
            .into_owned();
    }
    normalize_times(&s, now_secs())
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Only timestamps from the real clock are normalized: those whose wall-clock part lies
/// within 16 h of `now` (UTC), which covers every local offset (deploy events, sync.toml,
/// `datetime.now()` names). Seeded, deterministic timestamps (2024/2025 in the cases) stay
/// as printed. A real-clock one becomes `<TIME shape offset Δ>`: the shape keeps the
/// format (digits as `n`, separators, fraction length), the UTC-offset suffix stays
/// literal, and `Δ` is the wall-clock part minus UTC now rounded to 30 min, so a local vs
/// UTC difference or a format difference still shows.
pub fn normalize_times(s: &str, now: i64) -> String {
    let re = regex::Regex::new(
        r"(\d{4})-(\d{2})-(\d{2})([ T])(\d{2}):(\d{2}):(\d{2})(\.\d+)?(Z|[+-]\d{2}:?\d{2})?",
    )
    .expect("static regex");
    re.replace_all(s, |c: &regex::Captures| {
        let n = |i: usize| c[i].parse::<i64>().unwrap_or(0);
        let wall = days_from_civil(n(1), n(2), n(3)) * 86_400 + n(5) * 3600 + n(6) * 60 + n(7);
        let delta = wall - now;
        if delta.abs() > 16 * 3600 {
            return c[0].to_owned();
        }
        let offset = c.get(9).map_or("", |m| m.as_str());
        let body = &c[0][..c[0].len() - offset.len()];
        let shape: String = body
            .chars()
            .map(|ch| if ch.is_ascii_digit() { 'n' } else { ch })
            .collect();
        let half_hours = (delta as f64 / 1800.0).round() as i64;
        format!("<TIME {shape}{offset} {:+}m>", half_hours * 30)
    })
    .into_owned()
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Hinnant's `days_from_civil`).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// A case's own `DOCKER_HOST` or `__SAM_RS_FINCH_SOCKET`: a `unix://` socket inside the
/// case's work dir, or the Docker case's no-pull proxy (standing in for finch-daemon: both
/// speak the Docker API). Never a daemon socket directly (`unshare -rn` does not isolate
/// filesystem sockets), and never through a symlink in the case dir: a connect follows it, so
/// `<CASE>/x.sock -> /run/finch.sock` would reach the real daemon.
pub fn finch_stand_in_allowed(url: &str, case_dir: &Path, proxy: Option<&Path>) -> bool {
    let Some(path) = url.strip_prefix("unix://") else {
        return false;
    };
    let path = Path::new(path);
    if Some(path) == proxy {
        return true;
    }
    if !path.starts_with(case_dir) || path.components().any(|c| c.as_os_str() == "..") {
        return false;
    }
    // The socket and every directory between it and the case dir: no symlink.
    !path
        .ancestors()
        .take_while(|p| *p != case_dir)
        .any(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()))
}

/// Whether `text` names an AWS host a client could connect to. The text is lower-cased and
/// `\/`, `%2f`, `%3a` decoded first; every `*.amazonaws.com[.cn]`, `*.api.aws` and `*.on.aws`
/// host is flagged except an IAM service principal: a region-less `<svc>.amazonaws.com[.cn]`
/// standing alone as a value (`"Service": "lambda.amazonaws.com"`, YAML `Service: x`, a list
/// item), not glued to `=`, a scheme, a port or a path, and not on an endpoint/url/host key.
pub fn names_aws_endpoint(text: &str) -> bool {
    static HOST: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static PRINCIPAL: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let host = HOST.get_or_init(|| {
        regex::Regex::new(
            r"[a-z0-9.-]*\.(?:amazonaws\.com(?:\.cn)?|api\.aws|on\.aws)\.?(?:[^a-z0-9-]|$)",
        )
        .expect("valid regex")
    });
    let principal = PRINCIPAL.get_or_init(|| {
        regex::Regex::new(r"^[a-z0-9-]+\.amazonaws\.com(?:\.cn)?$").expect("valid regex")
    });
    let t = text
        .to_lowercase()
        .replace("\\/", "/")
        .replace("%2f", "/")
        .replace("%3a", ":");
    host.find_iter(&t).any(|m| {
        let tok = m
            .as_str()
            .trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
        let after = &t[m.start() + tok.len()..];
        let before = &t[..m.start()];
        let open = before.chars().next_back();
        let close = after.chars().next();
        let standalone = matches!(
            open,
            None | Some('"' | '\'' | ' ' | '\t' | '\n' | '[' | ',')
        ) && matches!(
            close,
            None | Some('"' | '\'' | '\\' | ' ' | '\t' | '\r' | '\n' | ',' | ']' | '}')
        );
        // The key the value belongs to: the last word before it on its line.
        let line = before.rsplit('\n').next().unwrap_or("");
        let key = line
            .trim_end_matches(|c: char| " \t\"'=:\\[,".contains(c))
            .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .next()
            .unwrap_or("");
        let endpoint_key = ["endpoint", "url", "host"].iter().any(|k| key.contains(k));
        !(principal.is_match(tok) && standalone && !endpoint_key)
    })
}

#[cfg(test)]
mod real_home_guard_tests {
    /// r16 fix pass: another program's lock and temp files in the real HOME are not the
    /// case's writes; any other new top-level entry still is, near-misses included.
    #[test]
    fn foreign_lock_files_are_not_a_change_and_others_still_are() {
        let home = tempfile::tempdir().unwrap();
        let before = super::real_home_state_at(home.path());
        for f in [".claude.json.lock", ".claude.json.tmp.12345.1764630000000"] {
            std::fs::write(home.path().join(f), "").unwrap();
        }
        let after = super::real_home_state_at(home.path());
        assert!(
            super::real_home_changes(&before, &after).is_empty(),
            "{after:?}"
        );
        for f in [
            "evil.txt",
            ".claude.json.lockx",
            ".claude.json.tmp.x",
            ".claude.json.tmp.",
        ] {
            std::fs::write(home.path().join(f), "").unwrap();
        }
        let after = super::real_home_state_at(home.path());
        let changes = super::real_home_changes(&before, &after);
        assert_eq!(changes.len(), 4, "{changes:?}");
        assert!(
            changes.iter().all(|c| c.ends_with(" appeared")),
            "{changes:?}"
        );
    }

    /// review r14 m2: a dir under a watched tree that cannot be listed is recorded as an
    /// error and reported as an environment error, not as its whole subtree having gone.
    #[cfg(unix)]
    #[test]
    fn unreadable_dir_is_an_environment_error_not_went() {
        use std::os::unix::fs::PermissionsExt as _;
        struct Restore(std::path::PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let home = tempfile::tempdir().unwrap();
        let locked = home.path().join(".aws-sam/locked");
        std::fs::create_dir_all(locked.join("cache")).unwrap();
        std::fs::write(locked.join("cache/f"), "x").unwrap();
        let before = super::real_home_state_at(home.path());
        assert!(
            super::real_home_errors(&before, &before).is_empty(),
            "{before:?}"
        );
        assert!(before.contains_key(&locked.join("cache/f").display().to_string()));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let _restore = Restore(locked.clone());
        // Root (CAP_DAC_OVERRIDE) lists it anyway, so the check only runs when the listing
        // really fails (as `unreadable_override_names_the_path` in sam-local).
        if std::fs::read_dir(&locked).is_ok() {
            return;
        }
        let after = super::real_home_state_at(home.path());
        assert_eq!(
            after
                .get(&format!("{} (read_dir)", locked.display()))
                .map(String::as_str),
            Some("<error PermissionDenied (os error 13)>"),
            "{after:?}"
        );
        let errors = super::real_home_errors(&before, &after);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains("PermissionDenied") && errors[0].ends_with("(after the case)"),
            "{errors:?}"
        );
        // Without the error check the verdict would read the unreadable subtree as gone.
        assert!(super::real_home_changes(&before, &after)
            .iter()
            .any(|c| c.ends_with("cache/f went")));
    }

    /// A HOME that cannot be listed at all (here: missing) is an error too, while a real
    /// removal under a watched tree is still "went" with no error.
    #[test]
    fn missing_home_is_an_error_and_a_removal_still_went() {
        let home = tempfile::tempdir().unwrap();
        let gone = home.path().join("nope");
        let state = super::real_home_state_at(&gone);
        assert_eq!(
            state
                .get(&format!("{} (read_dir)", gone.display()))
                .map(String::as_str),
            Some("<error NotFound (os error 2)>"),
            "{state:?}"
        );
        assert_eq!(super::real_home_errors(&state, &state).len(), 2);

        let f = home.path().join(".aws-sam/metadata.json");
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, "{}").unwrap();
        let before = super::real_home_state_at(home.path());
        std::fs::remove_file(&f).unwrap();
        let after = super::real_home_state_at(home.path());
        assert!(super::real_home_errors(&before, &after).is_empty());
        // (`.aws-sam` itself may also read "changed": its mtime, at the clock's granularity.)
        let changes = super::real_home_changes(&before, &after);
        assert!(
            changes.contains(&format!("{} went", f.display())),
            "{changes:?}"
        );
    }
}

#[cfg(test)]
mod interrupt_tests {
    use super::interrupt;
    use std::process::Command;
    use std::time::{Duration, Instant};

    /// r16: `interrupt_after_ms` on a child that already exited returns once it is gone
    /// instead of sleeping out the delay (the `sync --code` cases' 180 s), and sends nothing.
    #[test]
    fn returns_early_once_the_child_has_exited() {
        let mut child = Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        let start = Instant::now();
        interrupt(pid, 60_000, 30_000, None, None).unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
    }

    /// A child still running at `interrupt_after_ms` gets its SIGINT then, not earlier. A
    /// test run started in the background by a non-interactive shell inherits SIGINT ignored
    /// (and passes that on to `sleep`); the child then ends by the group SIGKILL `kill_ms`
    /// later, which still shows the delay was honoured on a live child.
    #[test]
    fn interrupts_a_live_child_after_the_delay() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        let mut child = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        let start = Instant::now();
        let t = std::thread::spawn(move || interrupt(pid, 400, 1_000, None, None));
        let status = child.wait().unwrap();
        let waited = start.elapsed();
        t.join().unwrap().unwrap();
        assert!(matches!(status.signal(), Some(2 | 9)), "{status:?}");
        assert!(waited >= Duration::from_millis(400), "{waited:?}");
        assert!(waited < Duration::from_secs(10), "{waited:?}");
    }
}

#[cfg(test)]
mod run_token_tests {
    use super::{
        archive_image, cases, normalize, run_image_name, run_token, strip_run, with_run_token,
    };
    use serde_json::{json, Value};

    /// Review r13 m2: the end-of-run image check picks exactly this process's tags.
    #[test]
    fn select_run_images_picks_only_this_pids_tags() {
        let refs = "m2imagefunction:v1-m2run123x0\n\
                    m2-li-image-m2run123x7:rapid-x86_64\n\
                    127.0.0.1:5000/m2-repo:m2-pkg-image-m2run123x2-9d0ef31f4c54-v1\n\
                    m2imagefunction:v1-m2run1234x0\n\
                    m2imagefunction:v1-m2run12x3\n\
                    m2imagefunction:v1\n\
                    public.ecr.aws/lambda/python:3.13-x86_64\n";
        assert_eq!(
            super::select_run_images(refs, 123),
            vec![
                "m2imagefunction:v1-m2run123x0",
                "m2-li-image-m2run123x7:rapid-x86_64",
                "127.0.0.1:5000/m2-repo:m2-pkg-image-m2run123x2-9d0ef31f4c54-v1",
            ]
        );
        assert!(super::select_run_images(refs, 99).is_empty());
        // The pid the end-of-run check uses is the one run_token embeds.
        let own = format!("m2fn:v1{}", run_token());
        assert_eq!(
            super::select_run_images(&own, std::process::id()),
            vec![own]
        );
    }

    /// Review r13 m3: the harness's own normalization (what `run_case`'s `norm` calls) drops
    /// the run token; another run's token stays visible, so a mix-up would show.
    #[test]
    fn normalize_strips_this_runs_token() {
        let run = run_token();
        let root = std::path::Path::new("/nonexistent-m2-root");
        let printed = format!(
            "Successfully tagged m2fn:v1{run}\nm2-li{run}-9d0ef31f4c54-v1\n{}/case/x\n",
            root.display()
        );
        assert_eq!(
            normalize(&printed, root, None, &run),
            "Successfully tagged m2fn:v1\nm2-li-9d0ef31f4c54-v1\n<CASE>/x\n"
        );
        assert_eq!(
            strip_run("m2-repo:m2-pkg-image-m2run7x3-9d0ef31f4c54-v1", "-m2run7x3"),
            "m2-repo:m2-pkg-image-9d0ef31f4c54-v1"
        );
        assert_eq!(strip_run("tag:v1-m2run9x9", "-m2run7x3"), "tag:v1-m2run9x9");
        assert_eq!(strip_run("unchanged", ""), "unchanged");
    }

    #[test]
    fn tokens_differ_per_run_and_fit_image_names() {
        let (a, b) = (run_token(), run_token());
        assert_ne!(a, b);
        let pid = format!("-m2run{}x", std::process::id());
        assert!(a.starts_with(&pid) && b.starts_with(&pid), "{a} {b}");
        // A valid tag suffix and repository component: lowercase alnum and `-`.
        assert!(a
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'));
    }

    #[test]
    fn spec_strings_get_the_token_and_outputs_lose_it() {
        let case = super::Case {
            id: "build/x".into(),
            command: "build".into(),
            dir: "/nonexistent".into(),
            spec: json!({
                "args": ["build"],
                "cleanup_images": ["m2fn:v1<RUN>", "m2-li<RUN>:rapid-x86_64"],
                "build_images": [["m2-li<RUN>:v1", "img"]],
                "image_files": {"image": "m2fn:v1<RUN>", "prefix": "var/task/"},
                "docker": true,
            }),
        };
        let run = "-m2run7x3";
        let c = with_run_token(&case, run);
        assert_eq!(
            c.spec["cleanup_images"],
            json!(["m2fn:v1-m2run7x3", "m2-li-m2run7x3:rapid-x86_64"])
        );
        assert_eq!(c.spec["build_images"][0][0], json!("m2-li-m2run7x3:v1"));
        assert_eq!(c.spec["image_files"]["image"], json!("m2fn:v1-m2run7x3"));
        assert_eq!(c.spec["docker"], json!(true));
        assert_eq!(
            run_image_name("m2-pkg-image:v1", run),
            "m2-pkg-image-m2run7x3:v1"
        );
        assert_eq!(
            run_image_name("127.0.0.1:5000/m2", run),
            "127.0.0.1:5000/m2-m2run7x3"
        );
    }

    /// Regression (r13): no container case may create or remove a fixed image name, which a
    /// concurrent m2 run on the same daemon would share. A case that succeeds creates its
    /// `cleanup_images`, so each needs `<RUN>`; a `load_images` archive's tags must be listed
    /// in their per-run form.
    #[test]
    fn container_cases_name_their_images_per_run() {
        let mut bad = Vec::new();
        for c in cases().into_iter().filter(|c| c.container()) {
            let expected: Value = std::fs::read_to_string(c.expected_path())
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or(Value::Null);
            // Review r13 n5: the exemption for failing cases assumes they fail before tagging
            // any image (image-failing-step, image-missing-dockerfile today). A case that
            // tags an image and then fails must use `<RUN>` anyway.
            let succeeds = expected["exit_code"].as_i64() == Some(0);
            let strs = |k: &str| -> Vec<String> {
                c.spec[k]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            };
            let cleanup = strs("cleanup_images");
            for i in &cleanup {
                if succeeds && !i.contains("<RUN>") {
                    bad.push(format!("{}: cleanup_images {i} has no <RUN>", c.id));
                }
            }
            for b in c.spec["build_images"].as_array().into_iter().flatten() {
                let t = b[0].as_str().unwrap_or("");
                if !t.contains("<RUN>") {
                    bad.push(format!("{}: build_images {t} has no <RUN>", c.id));
                }
            }
            if let Some(i) = c.spec["image_files"]["image"].as_str() {
                if !i.contains("<RUN>") {
                    bad.push(format!("{}: image_files {i} has no <RUN>", c.id));
                }
            }
            for f in strs("load_images") {
                let (_, tags) = archive_image(&c.dir.join("input").join(&f)).unwrap();
                for t in tags {
                    let want = run_image_name(&t, "<RUN>");
                    if !cleanup.contains(&want) {
                        bad.push(format!(
                            "{}: {f} tag {t}: cleanup_images lacks {want}",
                            c.id
                        ));
                    }
                }
            }
        }
        assert!(bad.is_empty(), "{bad:#?}");
    }
}

#[cfg(test)]
mod failed_build_container_tests {
    use super::{select_failed_build_containers, BuildContainer};

    fn t(s: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(s).unwrap().into()
    }

    fn c(id: &str, created: &str, cmd: &str, from_ancestor: bool) -> BuildContainer {
        BuildContainer {
            id: format!("{id}{}", "0".repeat(64 - id.len())),
            created: created.into(),
            cmd: cmd.into(),
            from_ancestor,
        }
    }

    #[test]
    fn picks_only_this_runs_failed_step_container() {
        let out = "Step 2/2 : RUN exit 3\n ---> Running in aaaaaaaaaaaa\nThe command '/bin/sh -c exit 3' returned a non-zero code: 3\n";
        let (since, until) = (t("2026-11-30T07:00:00Z"), t("2026-11-30T07:01:00Z"));
        let cmd = "/bin/sh -c exit 3";
        let mine = c("aaaaaaaaaaaa", "2026-11-30T07:00:10.123456789Z", cmd, true);
        let candidates = vec![
            mine.clone(),
            // Another session's identical container in the same window: not named by this
            // run's output.
            c("bbbbbbbbbbbb", "2026-11-30T07:00:20Z", cmd, true),
            // Named, but created outside the window (an older run's id reused in a log).
            c("aaaaaaaaaaaa1", "2026-11-30T06:00:00Z", cmd, true),
            // Named, in window, but another image or another command.
            c("aaaaaaaaaaaa2", "2026-11-30T07:00:30Z", cmd, false),
            c(
                "aaaaaaaaaaaa3",
                "2026-11-30T07:00:30Z",
                "/bin/sh -c exit 4",
                true,
            ),
            // Unparseable creation time: never removed.
            c("aaaaaaaaaaaa4", "yesterday", cmd, true),
        ];
        assert_eq!(
            select_failed_build_containers(out, &candidates, since, until, cmd),
            vec![mine.id]
        );
        // Output naming no container selects nothing.
        assert!(
            select_failed_build_containers("Build Failed\n", &candidates, since, until, cmd)
                .is_empty()
        );
    }
}

#[cfg(test)]
mod host_lock_tests {
    use super::{cases, cold_build_lock_path, HostLock, FINCH_SOCKET};
    use std::path::Path;
    use std::time::{Duration, Instant};

    #[test]
    fn host_lock_excludes_a_second_holder_until_dropped() {
        // Review r13 n1: the lock file lives in a temp dir removed with it.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.lock");
        let first = HostLock::acquire(&path).unwrap();
        let p = path.clone();
        let t = std::thread::spawn(move || {
            let start = Instant::now();
            let _second = HostLock::acquire(&p).unwrap();
            start.elapsed()
        });
        std::thread::sleep(Duration::from_millis(700));
        drop(first);
        let waited = t.join().unwrap();
        assert!(waited >= Duration::from_millis(600), "{waited:?}");
    }

    /// Review r13 n2: a lock that cannot be taken says why.
    #[test]
    fn host_lock_failure_names_the_cause() {
        let err = HostLock::acquire(Path::new("/nonexistent-m2-dir/x.lock"))
            .err()
            .expect("no such dir");
        assert!(err.contains("/nonexistent-m2-dir/x.lock"), "{err}");
        assert!(err.contains("exit status"), "{err}");
        assert!(err.contains("No such file or directory"), "{err}");
    }

    /// Child side of `cold_build_lock_path_ignores_the_environment`: prints the paths when
    /// the parent asks for them (otherwise a no-op).
    #[test]
    fn cold_build_lock_path_probe() {
        if std::env::var_os("M2_LOCK_PATH_PROBE").is_some() {
            println!(
                "M2LOCK {} {}",
                cold_build_lock_path(Path::new("/var/run/docker.sock")).display(),
                cold_build_lock_path(Path::new(FINCH_SOCKET)).display()
            );
        }
    }

    /// Review r13 m1: one path per daemon, under /tmp, whatever the caller's environment. The
    /// probe runs in child processes (no env mutation in this multi-threaded test binary):
    /// with XDG_RUNTIME_DIR and TMPDIR unset, and set to other dirs.
    #[test]
    fn cold_build_lock_path_ignores_the_environment() {
        let probe = |set: bool| -> String {
            let mut c = std::process::Command::new(std::env::current_exe().unwrap());
            c.args([
                "cold_build_lock_path_probe",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("M2_LOCK_PATH_PROBE", "1");
            if set {
                c.env("XDG_RUNTIME_DIR", "/nonexistent-xdg")
                    .env("TMPDIR", "/nonexistent-tmp");
            } else {
                c.env_remove("XDG_RUNTIME_DIR").env_remove("TMPDIR");
            }
            let out = String::from_utf8(c.output().unwrap().stdout).unwrap();
            out.lines()
                .find_map(|l| l.split_once("M2LOCK ").map(|(_, p)| p.to_owned()))
                .unwrap_or_else(|| panic!("no probe line in {out}"))
        };
        let (unset, set) = (probe(false), probe(true));
        assert_eq!(unset, set);
        let (docker, finch) = unset.split_once(' ').unwrap();
        assert_ne!(docker, finch, "Docker and Finch need separate locks");
        assert!(docker.starts_with("/tmp/sam-rs-m2-cold-build-"), "{docker}");
        assert_eq!(
            docker,
            cold_build_lock_path(Path::new("/var/run/docker.sock"))
                .display()
                .to_string()
        );
        // One daemon, two spellings (`/var/run` is a symlink to `/run` where both exist).
        if Path::new("/run/docker.sock").exists() && Path::new("/var/run/docker.sock").exists() {
            assert_eq!(
                cold_build_lock_path(Path::new("/run/docker.sock")),
                cold_build_lock_path(Path::new("/var/run/docker.sock"))
            );
        }
    }

    /// Regression (r13, `build/fix-image-context` read `Using cache` when two m2 runs
    /// overlapped): a successful container case whose recorded legacy-builder log has a step
    /// after `FROM` (`Step 2/`) depends on a cold layer cache and must hold the lock. (A
    /// failing `RUN` step is never cached, so failing builds are exempt.)
    #[test]
    fn cold_cache_cases_hold_the_lock() {
        let mut bad = Vec::new();
        for c in cases().into_iter().filter(|c| c.container()) {
            let Ok(text) = std::fs::read_to_string(c.expected_path()) else {
                continue;
            };
            let v: serde_json::Value = serde_json::from_str(&text).unwrap();
            let log = format!("{}{}", v["stdout"], v["stderr"]);
            if v["exit_code"] == 0 && log.contains("Step 2/") && c.spec["cold_build_cache"] != true
            {
                bad.push(c.id);
            }
        }
        assert!(bad.is_empty(), "need cold_build_cache: {bad:?}");
    }
}

#[cfg(test)]
mod endpoint_guard_tests {
    use super::{finch_stand_in_allowed, names_aws_endpoint};
    use std::path::Path;

    #[test]
    fn endpoints_and_registries_are_flagged() {
        for t in [
            "https://s3.us-east-1.amazonaws.com/bucket",
            "--endpoint-url http://lambda.us-east-1.amazonaws.com",
            "AWS_ENDPOINT_URL=sts.amazonaws.com",
            "host: dynamodb.us-west-2.amazonaws.com:443",
            "123456789012.dkr.ecr.us-east-1.amazonaws.com/repo",
            "F=1.dkr.ecr.us-east-1.amazonaws.com",
            // A region-less host on an endpoint/url/host key is not a principal.
            r#"endpoint = "sts.amazonaws.com""#,
            r#"{"Url": "lambda.amazonaws.com"}"#,
            "sts.amazonaws.com:443",
            "https://m2hello.lambda-url.us-east-1.on.aws/",
            "s3.cn-north-1.amazonaws.com.cn/b",
        ] {
            assert!(names_aws_endpoint(t), "{t}");
        }
    }

    /// Review r10/w4 F3: real-endpoint spellings the narrowed guard lets through. The first
    /// group was caught by the old `contains("amazonaws.com")` guard (regressions); the second
    /// was missed by both (mixed case, dual-stack `api.aws` / `on.aws`).
    #[test]
    fn review_r10_w4_endpoint_spellings_are_flagged() {
        let regressions = [
            r#"{"Url": "https:\/\/s3.us-east-1.amazonaws.com\/b"}"#,
            "https%3A%2F%2Fsts.us-east-1.amazonaws.com",
            "endpoint_url = sts.us-east-1.amazonaws.com",
            "s3.us-east-1.amazonaws.com.:443",
            "123456789012.dkr.ecr-fips.us-east-1.amazonaws.com",
            "host=lambda.us-east-1.amazonaws.com",
        ];
        let both_missed = [
            "HTTPS://S3.US-EAST-1.AMAZONAWS.COM/b",
            "https://lambda.us-east-1.api.aws",
            "123456789012.dkr-ecr.us-east-1.on.aws/repo",
        ];
        let missed: Vec<&str> = regressions
            .iter()
            .chain(&both_missed)
            .copied()
            .filter(|t| !names_aws_endpoint(t))
            .collect();
        assert!(missed.is_empty(), "not flagged: {missed:#?}");
    }

    #[test]
    fn finch_backstop_flags_images_a_case_did_not_build() {
        let case = super::Case {
            id: "build/x".into(),
            command: "build".into(),
            dir: "/nonexistent".into(),
            spec: serde_json::json!({
                "finch": true,
                "cleanup_images": ["m2fn:finch-real"],
                "images": ["public.ecr.aws/lambda/python:3.12-x86_64"],
            }),
        };
        let before = vec!["public.ecr.aws/lambda/python:3.12-x86_64".to_owned()];
        let after: Vec<String> = [
            "public.ecr.aws/lambda/python:3.12-x86_64",
            "public.ecr.aws/lambda/python:3.12-rapid-x86_64",
            "samcli/lambda-python:3.12-x86_64-abc",
            "m2fn:finch-real",
            "sha256:0123",
            "public.ecr.aws/lambda/nodejs:22-x86_64",
            // Review r11 m4: a `-rapid-` name the case's images do not explain.
            "public.ecr.aws/lambda/nodejs:22-rapid-x86_64",
        ]
        .map(str::to_owned)
        .to_vec();
        assert_eq!(
            super::finch_unexpected_images(&case, &before, &after),
            [
                "samcli/lambda-python:3.12-x86_64-abc",
                "public.ecr.aws/lambda/nodejs:22-x86_64",
                "public.ecr.aws/lambda/nodejs:22-rapid-x86_64"
            ]
        );
    }

    /// Review r11 m6: RIE prints its logfmt fields in either order; both sort the same.
    #[test]
    fn rie_logfmt_fields_sort_by_key() {
        let a = "x\n<RIETIME> [ERROR] (rapid) Invoke failed error=errResetReceived InvokeID=<UUID>\nEND\n";
        let b = "x\n<RIETIME> [ERROR] (rapid) Invoke failed InvokeID=<UUID> error=errResetReceived\nEND\n";
        let want = "x\n<RIETIME> [ERROR] (rapid) Invoke failed InvokeID=<UUID> error=errResetReceived\nEND\n";
        assert_eq!(super::sort_rie_logfmt(a), want);
        assert_eq!(super::sort_rie_logfmt(b), want);
        assert_eq!(super::sort_rie_logfmt(want), want);
        // Not a (rapid) line, or no fields: unchanged.
        let other = "level=info b=2 a=1\n<T> [INFO] (rapid) exec '/var/runtime/bootstrap' (cwd=/var/task, handler=)\n";
        assert_eq!(super::sort_rie_logfmt(other), other);
        // A real-raw RIE line, before the case normalizers ran.
        assert_eq!(
            super::normalize_docker(
                "28 Nov 2026 08:00:00,123 [ERROR] (rapid) Invoke failed error=e InvokeID=1-2"
            ),
            "28 Nov 2026 08:00:00,123 [ERROR] (rapid) Invoke failed InvokeID=1-2 error=e"
        );
    }

    const RIE_TEARDOWN: &str = "[ERROR] [1796067071324] LAMBDA_RUNTIME Failed to get next invocation. No Response from endpoint\n";
    const REPORT: &str = "REPORT RequestId: <UUID>\tDuration: <N> ms\n";
    const ACCESS: &str = "<TIME> 127.0.0.1 - - \"POST\" 200 -\n";
    const START: &str = "START RequestId: <UUID> Version: $LATEST\n";
    const INVOKING: &str = "Invoking app.lambda_handler (python3.13)\n";

    /// r14: the RIE runtime's teardown line (r13 `warm-eager`, r12 `hello` sightings) is
    /// dropped on both sides where the teardown race puts it (review r14 m1).
    #[test]
    fn rie_teardown_line_is_dropped() {
        let line = RIE_TEARDOWN;
        // Cold teardown after the closing newline (upstream; sam-rs since cfa7c23), before
        // the access log line and before the next invoke.
        assert_eq!(
            super::normalize_docker(&format!("{START}{REPORT}\n{line}{ACCESS}{INVOKING}")),
            format!("{START}{REPORT}\n{ACCESS}{INVOKING}")
        );
        // Cold teardown before the closing newline (the r12 `hello` / r10 `hook-terraform`
        // position: right after REPORT).
        assert_eq!(
            super::normalize_docker(&format!("{REPORT}{line}\n{ACCESS}")),
            format!("{REPORT}\n{ACCESS}")
        );
        // Warm shutdown: the end of the stream, after the last access log line; two warm
        // containers' lines in a row, with two invokes before them.
        let two = format!("{REPORT}\n{ACCESS}{REPORT}\n{ACCESS}");
        assert_eq!(super::normalize_docker(&format!("{two}{line}")), two);
        assert_eq!(super::normalize_docker(&format!("{two}{line}{line}")), two);
        // Two cold invokes, one line each.
        let cold = format!("{REPORT}\n{line}{ACCESS}{REPORT}{line}\n{ACCESS}");
        assert_eq!(
            super::normalize_docker(&cold),
            format!("{REPORT}\n{ACCESS}{REPORT}\n{ACCESS}")
        );
    }

    /// r14 m1: anywhere the teardown race cannot put it, the line stays and compares; so do
    /// other runtime error lines.
    #[test]
    fn rie_teardown_line_is_kept_elsewhere() {
        let line = RIE_TEARDOWN;
        for kept in [
            // Before any invoke finished (no REPORT yet), even after a blank line or at the end.
            format!("{INVOKING}\n{line}{START}"),
            format!("{INVOKING}{line}"),
            // Mid-invoke, between START and REPORT (an earlier invoke did finish).
            format!("{REPORT}\n{ACCESS}{START}{line}{REPORT}\n"),
            // After the access log line, with more output following (not the stream's end).
            format!("{REPORT}\n{ACCESS}{line}{INVOKING}"),
        ] {
            assert_eq!(super::normalize_docker(&kept), kept);
        }
        // More lines than invokes ran: one per REPORT is dropped, the rest stay.
        assert_eq!(
            super::normalize_docker(&format!("{REPORT}\n{line}{line}{ACCESS}")),
            format!("{REPORT}\n{line}{ACCESS}")
        );
        assert_eq!(
            super::normalize_docker(&format!("{REPORT}\n{ACCESS}{line}{line}")),
            format!("{REPORT}\n{ACCESS}{line}")
        );
        for kept in [
            "[ERROR] [1796067071324] LAMBDA_RUNTIME Failed to get next invocation, HTTP status: 500\n",
            "[ERROR] [1796067071324] LAMBDA_RUNTIME Failed to post handler success response\n",
            "x [ERROR] [1] LAMBDA_RUNTIME Failed to get next invocation. No Response from endpoint\n",
        ] {
            // In a position where the teardown line itself would be dropped.
            let s = format!("{REPORT}\n{kept}");
            assert_eq!(super::normalize_docker(&s), s);
        }
    }

    #[test]
    fn finch_dockerfile_froms() {
        let d = "ARG X\nFROM --platform=linux/amd64 public.ecr.aws/lambda/python:3.12 AS build\nRUN x\nFROM build AS final\nfrom scratch\nFROM m2.invalid/base:1\n";
        assert_eq!(
            super::dockerfile_froms(d).unwrap(),
            ["public.ecr.aws/lambda/python:3.12", "m2.invalid/base:1"]
        );
        assert!(super::dockerfile_froms("FROM scratch AS final\nCOPY a /\n")
            .unwrap()
            .is_empty());
        assert!(super::dockerfile_froms("FROM ${BASE}\n").is_err());
        assert_eq!(
            super::rapid_tag_of("public.ecr.aws/lambda/python:3.12-x86_64").as_deref(),
            Some("public.ecr.aws/lambda/python:3.12-rapid-x86_64")
        );
    }

    #[test]
    fn finch_stand_ins_never_name_the_host_finch_socket() {
        let case = Path::new("/tmp/m2-x/sandbox/case");
        let proxy = Some(Path::new("/tmp/m2-dp-x/docker.sock"));
        assert!(finch_stand_in_allowed(
            "unix:///tmp/m2-dp-x/docker.sock",
            case,
            proxy
        ));
        assert!(!finch_stand_in_allowed(
            "unix:///tmp/m2-dp-x/docker.sock",
            case,
            None
        ));
        assert!(!finch_stand_in_allowed(
            "unix:///var/run/docker.sock",
            case,
            proxy
        ));
        assert!(finch_stand_in_allowed(
            "unix:///tmp/m2-x/sandbox/case/finch.sock",
            case,
            proxy
        ));
        for bad in [
            "unix:///var/run/finch.sock",
            "unix:///run/finch.sock",
            "unix:////Applications/Finch/lima/data/finch/sock/finch.sock",
            "unix:///tmp/m2-x/sandbox/case/../../../../run/finch.sock",
            "/tmp/m2-x/sandbox/case/finch.sock",
            "tcp://127.0.0.1:2375",
        ] {
            assert!(!finch_stand_in_allowed(bad, case, proxy), "{bad}");
        }
    }

    /// Review r11 m2: a socket inside the case dir reached through a symlink (the socket
    /// itself or a directory on the way) is refused; a plain path, existing or not, is not.
    #[test]
    fn stand_in_sockets_are_not_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let case = dir.path().join("case");
        std::fs::create_dir_all(case.join("real")).unwrap();
        std::os::unix::fs::symlink("/run/finch.sock", case.join("finch.sock")).unwrap();
        std::os::unix::fs::symlink("/var/run", case.join("run")).unwrap();
        std::os::unix::fs::symlink(case.join("real"), case.join("inner")).unwrap();
        let url = |rel: &str| format!("unix://{}", case.join(rel).display());
        for bad in ["finch.sock", "run/docker.sock", "inner/x.sock"] {
            assert!(!finch_stand_in_allowed(&url(bad), &case, None), "{bad}");
        }
        for ok in ["no-docker.sock", "real/x.sock"] {
            assert!(finch_stand_in_allowed(&url(ok), &case, None), "{ok}");
        }
    }

    #[test]
    fn service_principals_are_allowed() {
        for t in [
            r#"{"Principal": {"Service": "lambda.amazonaws.com"}, "Effect": "Allow"}"#,
            r#""assume_role_policy":"{\"Service\":\"lambda.amazonaws.com\"}""#,
            "Service = [\"apigateway.amazonaws.com\", \"states.amazonaws.com\"]",
            r#"{"endpoint_configuration": [], "Service": "lambda.amazonaws.com"}"#,
            "Principal:\n  Service: lambda.amazonaws.com\n",
            r#"Service: ["states.amazonaws.com.cn"]"#,
            r#"oidc_client_id = "sts.amazonaws.com""#,
            "Service:\n  - cloudformation.amazonaws.com",
            "no aws host at all",
        ] {
            assert!(!names_aws_endpoint(t), "{t}");
        }
    }
}

#[cfg(test)]
mod time_tests {
    use super::{diff, normalize_times};
    use serde_json::json;

    /// r32: `traces/tail-service-graph` failed one M5 run because the window's start had 0
    /// milliseconds, so the printed time had no fraction (`expected[2]: "  Start time: <TIME
    /// nnnn-nn-nn nn:nn:nn.nnnnnn+00:00 +0m>"`, `actual: "... nn:nn:nn+00:00 +0m>"`).
    #[test]
    fn a_zero_microsecond_fraction_is_the_same_time_shape() {
        let now = 1_764_115_200; // 2025-11-26 00:00:00 UTC
        let out =
            |t: &str| json!({"stdout": normalize_times(&format!("  Start time: {t}\n"), now)});
        let python = out("2025-11-26 00:00:05.123000+00:00");
        assert!(diff(&python, &out("2025-11-26 00:00:05+00:00")).is_empty());
        assert!(diff(&python, &out("2025-11-26 00:00:05.000001+00:00")).is_empty());
        let files = |t: &str| json!({"files": {"a.txt": normalize_times(t, now)}});
        assert!(diff(
            &files("2025-11-26T00:00:05.250000Z"),
            &files("2025-11-26T00:00:05Z")
        )
        .is_empty());
        // Any other difference in the shape still shows.
        assert!(!diff(&python, &out("2025-11-26 00:00:05.123+00:00")).is_empty());
        assert!(!diff(&python, &out("2025-11-26 00:00:05.123000")).is_empty());
        assert!(!diff(&python, &out("2025-11-26T00:00:05.123000+00:00")).is_empty());
        assert!(!diff(&python, &out("2025-11-26 09:00:05.123000+09:00")).is_empty());
    }

    #[test]
    fn real_clock_times_keep_shape_offset_and_zone() {
        let now = 1_764_115_200; // 2025-11-26 00:00:00 UTC
        assert_eq!(
            normalize_times("at 2025-11-26 00:00:05.123+00:00 x", now),
            "at <TIME nnnn-nn-nn nn:nn:nn.nnn+00:00 +0m> x"
        );
        // Tokyo local time without offset: the +9 h shows.
        assert_eq!(
            normalize_times("2025-11-26T09:00:04", now),
            "<TIME nnnn-nn-nnTnn:nn:nn +540m>"
        );
        // Seeded times far from now are kept as printed.
        assert_eq!(
            normalize_times("2024-01-01 09:01:00.050000+09:00", now),
            "2024-01-01 09:01:00.050000+09:00"
        );
    }
}

/// Removes each `Traceback (most recent call last):` block: the header, the indented frame
/// lines and the final `<module>.<Exception>: <message>` line.
pub fn strip_tracebacks(s: &str) -> String {
    let mut out = String::new();
    let mut lines = s.split_inclusive('\n').peekable();
    while let Some(l) = lines.next() {
        if l.trim_end() != "Traceback (most recent call last):" {
            out.push_str(l);
            continue;
        }
        while lines.peek().is_some_and(|n| n.starts_with(' ')) {
            lines.next();
        }
        lines.next();
    }
    out
}

pub fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    let Ok(rd) = std::fs::read_dir(from) else {
        return Ok(());
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let target = to.join(e.file_name());
        if e.file_type()?.is_symlink() {
            // Kept as a link (build-context cases test that a link is never followed).
            std::os::unix::fs::symlink(std::fs::read_link(e.path())?, target)?;
        } else if e.file_type()?.is_dir() {
            copy_tree(&e.path(), &target)?;
        } else {
            std::fs::copy(e.path(), target)?;
        }
    }
    Ok(())
}

/// `v` with the six-digit fraction of every `<TIME ...>` shape ([`normalize_times`])
/// removed. Python's `str(datetime)` and `isoformat()` print the microseconds only when they
/// are not 0, so a real-clock time printed with them has none one run in a million, or one
/// in a thousand when the value has millisecond precision (r32: `traces --tail` prints the
/// window the X-Ray fake echoes back, and the window's start is milliseconds on both sides).
/// [`diff`] compares through this: six fraction digits and none are the same shape, and
/// every other fraction length, the offset and the zone still count.
fn without_microsecond_shape(v: &Value) -> Value {
    match v {
        Value::String(s) => {
            let re =
                regex::Regex::new(r"(<TIME [^>]*nn:nn:nn)\.nnnnnn([^n])").expect("static regex");
            Value::String(re.replace_all(s, "$1$2").into_owned())
        }
        Value::Array(a) => Value::Array(a.iter().map(without_microsecond_shape).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, v)| (k.clone(), without_microsecond_shape(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Every difference between `expected` and `actual`, one line each (after
/// [`without_microsecond_shape`]).
pub fn diff(expected: &Value, actual: &Value) -> Vec<String> {
    let (expected, actual) = (
        &without_microsecond_shape(expected),
        &without_microsecond_shape(actual),
    );
    let mut out = Vec::new();
    let keys: std::collections::BTreeSet<&String> = expected
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, _)| k)
        .chain(actual.as_object().into_iter().flatten().map(|(k, _)| k))
        .collect();
    for k in keys {
        let (e, a) = (&expected[k], &actual[k]);
        if e != a {
            match (e.as_str(), a.as_str()) {
                (Some(es), Some(as_)) => {
                    out.push(format!("{k}: first differing line:"));
                    let (el, al): (Vec<&str>, Vec<&str>) =
                        (es.lines().collect(), as_.lines().collect());
                    let i = el.iter().zip(&al).take_while(|(x, y)| x == y).count();
                    if el.len() == al.len() && i == el.len() {
                        // Same lines: the difference is in line endings / the trailing newline.
                        let tail = |s: &str| {
                            let mut t: Vec<char> = s.chars().rev().take(40).collect();
                            t.reverse();
                            format!("{:?}", t.into_iter().collect::<String>())
                        };
                        out.push(format!("    expected tail: {}", tail(es)));
                        out.push(format!("    actual   tail: {}", tail(as_)));
                    } else {
                        out.push(format!("    expected[{i}]: {:?}", el.get(i)));
                        out.push(format!("    actual  [{i}]: {:?}", al.get(i)));
                    }
                }
                _ => match (e.as_object(), a.as_object()) {
                    // Trees and file maps: name each differing entry.
                    (Some(eo), Some(ao)) => {
                        let mut ks: Vec<&String> = eo.keys().chain(ao.keys()).collect();
                        ks.sort();
                        ks.dedup();
                        for kk in ks {
                            if eo.get(kk) != ao.get(kk) {
                                let show = |v: Option<&Value>| {
                                    let t =
                                        v.map(|v| v.to_string()).unwrap_or_else(|| "absent".into());
                                    t.chars().take(300).collect::<String>()
                                };
                                out.push(format!(
                                    "{k}.{kk}: expected {} got {}",
                                    show(eo.get(kk)),
                                    show(ao.get(kk))
                                ));
                            }
                        }
                    }
                    _ => out.push(format!("{k}: expected {e} got {a}")),
                },
            }
        }
    }
    out
}

pub fn has_executable(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(name).is_file()))
        .unwrap_or(false)
}

/// Outcome of one case in `check` mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    Fail(Vec<String>),
    /// Not run (missing tool, Docker case without `--docker`, no expected.json).
    Skip(String),
}

pub fn check(case: &Case, bin: &Path, docker: bool) -> Outcome {
    check_with(case, bin, docker, false)
}

/// [`check`], with Finch cases run when `finch` (`m2 check --finch`).
pub fn check_with(case: &Case, bin: &Path, docker: bool, finch: bool) -> Outcome {
    let strict = std::env::var_os("SAM_RS_STRICT").is_some_and(|v| v == "1");
    let skip = |why: String| {
        if strict {
            Outcome::Fail(vec![format!("{why}; SAM_RS_STRICT=1 does not skip it")])
        } else {
            Outcome::Skip(why)
        }
    };
    if case.docker() && !docker {
        return skip("Docker case (run `make m2` with Docker)".into());
    }
    if case.finch() && !finch {
        return skip(format!(
            "Finch case (run `make m2` with Finch reachable at {FINCH_SOCKET})"
        ));
    }
    if let Some(t) = case.requires().into_iter().find(|t| !has_executable(t)) {
        return Outcome::Skip(format!("{t} not on PATH"));
    }
    match upstream_dir() {
        None => return Outcome::Skip("no upstream dir (SAM_UPSTREAM_DIR)".into()),
        Some(u) => {
            if let Some((_, d)) = TEMPLATE_REPOS.iter().find(|(_, d)| !u.join(d).is_dir()) {
                return Outcome::Skip(format!("template snapshot {} missing", u.join(d).display()));
            }
        }
    }
    let Ok(text) = std::fs::read_to_string(case.expected_path()) else {
        return Outcome::Skip("no expected.json (run the oracle)".into());
    };
    let mut expected: Value = serde_json::from_str(&text).expect("expected.json parses");
    // Recordings made before the RIE field sort (review r11 m6) get it here too.
    if case.container() {
        if let Some(Value::String(e)) = expected.get_mut("stderr") {
            *e = sort_rie_logfmt(e);
        }
    }
    match run_case(case, &Side::Rust { bin: bin.into() }) {
        Ok(mut actual) => {
            if std::env::var_os("M2_SHOW_ACTUAL").is_some() {
                eprintln!("{}: {actual:#}", case.id);
            }
            if case.divergence().is_some() {
                if let Some(e) = divergence_broken(case, &actual) {
                    return Outcome::Fail(vec![e]);
                }
            }
            // `containers_left` is not compared with Python's count (Python sam leaks on some
            // signals): sam-rs must leave none, whatever upstream does.
            let mut d = Vec::new();
            if let Some(obj) = expected.as_object_mut() {
                obj.remove("containers_left");
                obj.remove("side_stderr");
                obj.remove("sigkilled");
            }
            let side_stderr = actual.as_object_mut().and_then(|o| o.remove("side_stderr"));
            if let Some(Value::Bool(true)) =
                actual.as_object_mut().and_then(|o| o.remove("sigkilled"))
            {
                d.push(
                    "sigkilled: sam-rs was still running 30 s after the signal and was killed"
                        .into(),
                );
            }
            if let Some(n) = actual
                .as_object_mut()
                .and_then(|o| o.remove("containers_left"))
            {
                if n != json!(0) {
                    d.push(format!(
                        "containers_left: {n} (sam-rs must remove every container it creates)"
                    ));
                }
            }
            if !d.is_empty() {
                if let Some(Value::String(e)) = &side_stderr {
                    let lines: Vec<&str> = e.lines().collect();
                    let tail = lines[lines.len().saturating_sub(60)..].join("\n");
                    d.push(format!("sam-rs stderr (last 60 lines):\n{tail}"));
                }
            }
            if let Some(obj) = expected.as_object_mut() {
                obj.remove("paired_lines");
            }
            if let Some(Value::Array(ps)) = actual
                .as_object_mut()
                .and_then(|o| o.remove("paired_lines"))
            {
                for (i, p) in ps.iter().enumerate() {
                    if p[0] != p[1] {
                        d.push(format!(
                            "paired_lines[{i}]: {} vs {} matching lines (sam-rs must print one per pair)",
                            p[0], p[1]
                        ));
                    }
                }
            }
            d.extend(diff(&expected, &actual));
            if d.is_empty() {
                Outcome::Pass
            } else {
                Outcome::Fail(d)
            }
        }
        Err(e) => Outcome::Fail(vec![e]),
    }
}

/// Review r16 F4: a failure line from a guard whose window is daemon- or host-wide, so a
/// case running at the same time can trip it: a real-HOME change, or a pull (Docker events)
/// or new image (Finch) the backstop saw.
pub fn shared_guard_failure(line: &str) -> bool {
    line.contains("the real HOME must stay untouched")
        || line.contains("docker events: the daemon pulled")
        || line.contains("Finch: image ")
}

/// Review r16 F4: the cases (indices) whose `[start, end)` window overlaps case `i`'s.
pub fn overlapping(windows: &[(std::time::Duration, std::time::Duration)], i: usize) -> Vec<usize> {
    let (s, e) = windows[i];
    (0..windows.len())
        .filter(|&j| j != i && windows[j].0 < e && s < windows[j].1)
        .collect()
}

/// Review r16 F4: with `jobs > 1`, every case that failed on a [`shared_guard_failure`] gets
/// one more failure line naming every case whose window overlapped its own, so the blame is
/// not put on the failing case alone. Detection is unchanged; `jobs == 1` adds nothing.
pub fn note_overlaps(
    ids: &[String],
    outcomes: &mut [Outcome],
    windows: &[(std::time::Duration, std::time::Duration)],
    jobs: usize,
) {
    if jobs <= 1 {
        return;
    }
    for (i, o) in outcomes.iter_mut().enumerate() {
        let Outcome::Fail(d) = o else {
            continue;
        };
        if !d.iter().any(|l| shared_guard_failure(l)) {
            continue;
        }
        let names: Vec<&str> = overlapping(windows, i)
            .into_iter()
            .map(|j| ids[j].as_str())
            .collect();
        d.push(format!(
            "M2_JOBS={jobs}: this guard sees the whole host or daemon, and {} other case(s) ran \
             during this one: {}; re-run with M2_JOBS=1 to attribute",
            names.len(),
            if names.is_empty() {
                "none".to_owned()
            } else {
                names.join(", ")
            }
        ));
    }
}

/// One leaf command, as the M2 report sees it.
pub struct Leaf {
    /// `local invoke`.
    pub name: String,
    /// Has a real body (`commands::IMPLEMENTED`).
    pub implemented: bool,
    /// Every upstream option parses with the same names, type and default (flag parity).
    pub flags_ok: bool,
    /// Upstream options / input modes it refuses (`commands::REFUSED_MODES`).
    pub refused: Vec<String>,
}

/// Prefix of the failure a `divergence` case reports when sam-rs's own side is not what
/// its `sam_rs_expect` pins ([`as_expected`] then rejects it).
const DIVERGENCE_BROKEN: &str = "sam_rs_expect:";

/// A `divergence` case is accepted only for the sam-rs behaviour it documents: every key
/// of `sam_rs_expect` (`exit_code`, `stdout`, `stderr`, ...) must equal sam-rs's result.
fn divergence_broken(case: &Case, actual: &Value) -> Option<String> {
    let Some(want) = case.spec["sam_rs_expect"].as_object() else {
        return Some(format!(
            "{DIVERGENCE_BROKEN} missing: a divergence case must pin sam-rs's own result"
        ));
    };
    let bad: Vec<String> = want
        .iter()
        .filter(|(k, v)| actual.get(k.as_str()) != Some(v))
        .map(|(k, v)| format!("{k}: want {v}, sam-rs gave {}", actual[k.as_str()]))
        .collect();
    (!bad.is_empty()).then(|| format!("{DIVERGENCE_BROKEN} {}", bad.join("; ")))
}

/// Both M2 readings and the report text.
pub struct Reading {
    pub text: String,
    /// `COMMANDS WORKING (strict)`.
    pub strict: usize,
    /// `COMMANDS CORE PATH`.
    pub core: usize,
}

/// Whether a case's outcome is what its markers say: unmarked (and `help`) cases must pass;
/// `gap` and `divergence` cases are expected to fail (a passing one has a stale marker).
pub fn as_expected(case: &Case, outcome: &Outcome) -> Result<(), String> {
    let marked = case.gap().is_some() || case.divergence().is_some();
    match (outcome, marked) {
        // Review r16 F9: a harness panic is never what a marker expects.
        (Outcome::Fail(d), _) if d.first().is_some_and(|l| l.starts_with(HARNESS_PANIC)) => {
            Err(format!("{}: {}", case.id, d[0]))
        }
        (Outcome::Fail(d), true) if d.first().is_some_and(|l| l.starts_with(DIVERGENCE_BROKEN)) => {
            Err(format!("{}: {}", case.id, d[0]))
        }
        (Outcome::Pass, false) | (Outcome::Fail(_), true) => Ok(()),
        (Outcome::Pass, true) => Err(format!(
            "{}: passes but is marked gap/divergence; remove the marker",
            case.id
        )),
        (Outcome::Fail(d), false) => Err(format!("{}:\n  {}", case.id, d.join("\n  "))),
        (Outcome::Skip(why), _) => Err(format!("{}: skipped: {why}", case.id)),
    }
}

/// Review r16 F9: the first failure line of a case whose harness code panicked ([`caught`]).
pub const HARNESS_PANIC: &str = "harness panic: ";

/// Review r16 F9: `f`'s outcome, or, when the harness panics in it (an `expect` on a case's
/// files, say), a failure that [`as_expected`] never accepts, printed at once on stderr, so
/// a pool worker's panic shows when it happens and fails the run instead of tearing the
/// scope down only after every other case has run.
pub fn caught(id: &str, f: impl FnOnce() -> Outcome) -> Outcome {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(o) => o,
        Err(p) => {
            let msg = p
                .downcast_ref::<&str>()
                .map(|s| (*s).to_owned())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "(not a string payload)".to_owned());
            eprintln!("m2: {id}: {HARNESS_PANIC}{msg} (this run fails)");
            Outcome::Fail(vec![format!("{HARNESS_PANIC}{msg}")])
        }
    }
}

/// The per-case verdict line of `m2 check`'s `-verdicts.txt` (the list two runs must agree
/// on): the id, the outcome, and whether it is what the case's markers say. A skip is
/// `skipped` (review r16 F8: the run's exit code ignores skips, so it is not UNEXPECTED).
pub fn verdict(c: &Case, o: &Outcome) -> String {
    let outcome = match o {
        Outcome::Pass => "PASS",
        Outcome::Fail(_) => "FAIL",
        Outcome::Skip(_) => "SKIP",
    };
    let fits = match (o, as_expected(c, o)) {
        (Outcome::Skip(_), _) => "skipped",
        (_, Ok(())) => "expected",
        (_, Err(_)) => "UNEXPECTED",
    };
    format!("{}\t{outcome}\t{fits}", c.id)
}

/// The M2 report (review r6/cli-wave1 §1.4).
///
/// A command is **WORKING (strict)** when (a) every upstream option parses (`flags_ok`),
/// (b) it refuses or ignores no upstream option or input mode (`refused` is empty), (c) its
/// case set covers every tag `coverage.json` requires (each documented mode's success path,
/// samconfig, `--profile`/`--region`, the main error paths) with no hand-recorded case
/// lacking a re-record plan, and (d) every counted case passes, none skipped.
///
/// **CORE PATH** is the earlier reading: implemented, and every counted case that does not
/// exercise a refused mode passes (at least one, none skipped).
///
/// Accepted divergences (upstream tracebacks) do not count. `--help` cases count like any
/// other case (sam-rs renders upstream's click pages, `sam_cli::help`), and are also summed
/// on the `HELP TEXT` line.
pub fn report(
    leaves: &[Leaf],
    results: &[(Case, Outcome)],
    coverage: &BTreeMap<String, Vec<String>>,
) -> Reading {
    let mut by_cmd: BTreeMap<&str, Vec<&(Case, Outcome)>> = BTreeMap::new();
    for r in results {
        by_cmd.entry(r.0.command.as_str()).or_default().push(r);
    }
    let mut text = String::new();
    let (mut strict, mut core) = (0, 0);
    // Every `--help` case: the commands', and the groups' (filed under `root`).
    let help_total = results.iter().filter(|r| r.0.help()).count();
    let help_pass = results
        .iter()
        .filter(|r| r.0.help() && r.1 == Outcome::Pass)
        .count();
    for leaf in leaves {
        let rs = by_cmd.get(leaf.name.as_str()).cloned().unwrap_or_default();
        let counted: Vec<_> = rs.iter().filter(|r| r.0.counted()).collect();
        let core_cases: Vec<_> = counted.iter().filter(|r| r.0.gap().is_none()).collect();
        let pass = counted.iter().filter(|r| r.1 == Outcome::Pass).count();
        let skip = counted
            .iter()
            .filter(|r| matches!(r.1, Outcome::Skip(_)))
            .count();
        let core_ok = leaf.implemented
            && !core_cases.is_empty()
            && core_cases.iter().all(|r| r.1 == Outcome::Pass);
        let covered: std::collections::BTreeSet<String> =
            counted.iter().flat_map(|r| r.0.covers()).collect();
        let required = coverage.get(&leaf.name).cloned().unwrap_or_default();
        let missing: Vec<&String> = required.iter().filter(|t| !covered.contains(*t)).collect();
        let unplanned: Vec<&str> = counted
            .iter()
            .filter(|r| r.0.hand_recorded().is_some_and(|p| p.trim().is_empty()))
            .map(|r| r.0.id.as_str())
            .collect();
        let strict_ok = core_ok
            && leaf.flags_ok
            && leaf.refused.is_empty()
            && !required.is_empty()
            && missing.is_empty()
            && unplanned.is_empty()
            && pass == counted.len();
        strict += usize::from(strict_ok);
        core += usize::from(core_ok);
        let status = if strict_ok {
            "WORKING"
        } else if core_ok {
            "CORE PATH"
        } else if !leaf.implemented {
            "not implemented"
        } else if counted.is_empty() {
            "no cases"
        } else if skip > 0 && pass + skip == counted.len() {
            "skipped"
        } else {
            "FAILING"
        };
        text.push_str(&format!(
            "  sam {:<28} {status:<16} cases {pass}/{}{}\n",
            leaf.name,
            counted.len(),
            if skip > 0 {
                format!(" ({skip} skipped)")
            } else {
                String::new()
            }
        ));
        if !leaf.implemented {
            continue;
        }
        if !leaf.flags_ok {
            text.push_str("      NOT STRICT: flag parity incomplete (m2_parity)\n");
        }
        for m in &leaf.refused {
            text.push_str(&format!("      REFUSED {m}\n"));
        }
        if !missing.is_empty() {
            let m: Vec<&str> = missing.iter().map(|s| s.as_str()).collect();
            text.push_str(&format!("      UNCOVERED {}\n", m.join(", ")));
        }
        for id in &unplanned {
            text.push_str(&format!(
                "      HAND-RECORDED without a re-record plan: {id}\n"
            ));
        }
        for r in &rs {
            let id = &r.0.id;
            match (&r.1, r.0.gap(), r.0.divergence(), r.0.help()) {
                (Outcome::Pass, ..) => {}
                (Outcome::Fail(_), Some(g), ..) => {
                    text.push_str(&format!("      GAP  {id} ({g})\n"))
                }
                (Outcome::Fail(f), None, Some(_), _)
                    if f.first().is_some_and(|l| l.starts_with(DIVERGENCE_BROKEN)) =>
                {
                    text.push_str(&format!("      FAIL {id} (divergence)\n        {}\n", f[0]))
                }
                (Outcome::Fail(_), None, Some(d), _) => {
                    text.push_str(&format!("      DIVERGES (accepted) {id}: {d}\n"))
                }
                (Outcome::Skip(why), ..) => text.push_str(&format!("      SKIP {id}: {why}\n")),
                (Outcome::Fail(d), None, None, _) => {
                    text.push_str(&format!("      FAIL {id}\n"));
                    for l in d {
                        text.push_str(&format!("        {l}\n"));
                    }
                }
            }
        }
    }
    let root: Vec<_> = results.iter().filter(|r| r.0.command == "root").collect();
    if !root.is_empty() {
        let p = root.iter().filter(|r| r.1 == Outcome::Pass).count();
        let failing: Vec<&str> = root
            .iter()
            .filter(|r| r.1 != Outcome::Pass)
            .map(|r| r.0.id.as_str())
            .collect();
        text.push_str(&format!(
            "  sam (root, not a command)          cases {p}/{}{}\n",
            root.len(),
            if failing.is_empty() {
                String::new()
            } else {
                format!(" (not passing: {})", failing.join(", "))
            }
        ));
    }
    text.push_str(&format!("HELP TEXT {help_pass} / {help_total} cases\n"));
    text.push_str(&format!(
        "COMMANDS WORKING (strict) {strict} / {}\n",
        leaves.len()
    ));
    text.push_str(&format!("COMMANDS CORE PATH {core} / {}\n", leaves.len()));
    Reading { text, strict, core }
}

/// Review r12 F1: the binary M2 runs as sam-rs. `SAM_RS_BIN` unset gives `default` (the
/// `target/<profile>/sam` next to the m2 example) and no header, as before. Set, it must name
/// an existing absolute executable file: a bare name would be looked up on PATH by
/// `Command::new` (Python sam is there), and a relative one would resolve under each case's
/// cwd. The value is canonicalized, and the header line (path plus the first 12 hex digits of
/// its sha256) goes first in `check` / `show-rs` output and in the report text.
pub fn sam_rs_bin(
    var: Option<&std::ffi::OsStr>,
    default: PathBuf,
) -> Result<(PathBuf, Option<String>), String> {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;
    let Some(raw) = var else {
        return Ok((default, None));
    };
    let p = Path::new(raw);
    if !p.is_absolute() {
        return Err(format!(
            "SAM_RS_BIN={} refused: give an absolute path to a sam-rs binary \
             (a bare name is looked up on PATH, a relative path under each case's cwd)",
            p.display()
        ));
    }
    let bin =
        std::fs::canonicalize(p).map_err(|e| format!("SAM_RS_BIN={} refused: {e}", p.display()))?;
    let md =
        std::fs::metadata(&bin).map_err(|e| format!("SAM_RS_BIN={} refused: {e}", p.display()))?;
    if !md.is_file() || md.permissions().mode() & 0o111 == 0 {
        return Err(format!(
            "SAM_RS_BIN={} refused: {} is not an executable file",
            p.display(),
            bin.display()
        ));
    }
    let bytes =
        std::fs::read(&bin).map_err(|e| format!("SAM_RS_BIN={} refused: {e}", p.display()))?;
    let sha = hex::encode(Sha256::digest(&bytes));
    let header = format!(
        "sam-rs binary: {} (SAM_RS_BIN override, sha256 {})\n",
        bin.display(),
        &sha[..12]
    );
    Ok((bin, Some(header)))
}

#[cfg(test)]
mod sam_rs_bin_tests {
    use super::sam_rs_bin;
    use std::ffi::OsStr;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    #[test]
    fn unset_keeps_the_default_path_and_prints_nothing() {
        let default = PathBuf::from("/nonexistent/target/debug/sam");
        assert_eq!(sam_rs_bin(None, default.clone()), Ok((default, None)));
    }

    #[test]
    fn absolute_executable_is_canonicalized_and_named_in_the_header() {
        let dir = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir(real.join("sub")).unwrap();
        let exe = real.join("sam");
        std::fs::write(&exe, b"abc").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A `..` in the value is folded away.
        let raw = real.join("sub/../sam");
        let (bin, header) = sam_rs_bin(Some(raw.as_os_str()), PathBuf::from("/d")).unwrap();
        assert_eq!(bin, exe);
        // sha256("abc") = ba7816bf8f01...
        assert_eq!(
            header.unwrap(),
            format!(
                "sam-rs binary: {} (SAM_RS_BIN override, sha256 ba7816bf8f01)\n",
                exe.display()
            )
        );
    }

    #[test]
    fn bare_name_is_refused() {
        let e = sam_rs_bin(Some(OsStr::new("sam")), PathBuf::from("/d")).unwrap_err();
        assert!(
            e.contains("SAM_RS_BIN=sam refused") && e.contains("absolute"),
            "{e}"
        );
    }

    #[test]
    fn relative_path_is_refused() {
        for raw in ["./target/release/sam", "target/release/sam", "../sam"] {
            let e = sam_rs_bin(Some(OsStr::new(raw)), PathBuf::from("/d")).unwrap_err();
            assert!(e.contains("absolute"), "{raw}: {e}");
        }
    }

    #[test]
    fn missing_or_non_executable_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope");
        let e = sam_rs_bin(Some(missing.as_os_str()), PathBuf::from("/d")).unwrap_err();
        assert!(e.contains("refused"), "{e}");
        let plain = dir.path().join("plain");
        std::fs::write(&plain, b"x").unwrap();
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).unwrap();
        let e = sam_rs_bin(Some(plain.as_os_str()), PathBuf::from("/d")).unwrap_err();
        assert!(e.contains("not an executable file"), "{e}");
        let e = sam_rs_bin(Some(dir.path().as_os_str()), PathBuf::from("/d")).unwrap_err();
        assert!(e.contains("not an executable file"), "{e}");
    }
}
