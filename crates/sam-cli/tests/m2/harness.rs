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
//! - `docker`: needs a Docker daemon and RIE (`SAM_RS_RIE_DIR`); not run by `cargo test`.
//! - `requires`: executables that must be on PATH (`npm`, `cfn-lint`, ...).
//! - `files`: output files to compare (relative to the case work dir).
//! - `ignore_stderr`: stderr is not compared (debug logs, tool output); with
//!   `stderr_tail: N` its last N lines still are.
//! - `stdin`: text fed to stdin (default: none, closed).
//! - `seed`: JSON state of the fake's JSON services before the run, by signing name
//!   (`logs`, `xray`, `serverlessrepo`, `lambda`, `schemas`, `states`, `apigateway` (v1 and v2), `cloudcontrolapi`, `kinesis`, `sqs`), plus
//!   `cloudformation.physical.<LogicalId>` physical ids for stack resources.
//! - `requests`: compare the JSON services' requests (method, path, query, sorted body).
//! - `state`: JSON services whose end state is compared (`["schemas"]`).
//! - `server`: the command is a long-running server (`local start-api`, `start-lambda`).
//!   `<PORT>` in `args` becomes a free 127.0.0.1 port; once the port accepts connections
//!   the harness sends `server.requests` in order (`{"method", "path", "headers", "body"}`,
//!   HTTP/1.1 with `Connection: close`), then SIGINT, and records every response's status,
//!   headers (lower-cased names, sorted; `Date`, `Server` and `server.ignore_headers`
//!   dropped) and body under `responses`. `server.ready_timeout` (seconds, default 120).
//!   Signal tests: `server.signal` (`INT`/`TERM`), `server.signal_on_stderr` (signal once
//!   stderr shows this text), `server.signal_after_ms` (signal while the requests run), and
//!   `server.count_containers` (record `containers_left`: containers mounting the work dir
//!   after exit, then remove them; sam-rs must leave 0, Python's count is informational).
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
//!   `HOME` refused; `__SAM_CLI_APP_DIR` only inside `<CASE>`).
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
//!   `interrupt_on`, counted from the first fake request line containing that text.
//! - `list_dirs`: directories (relative to the work dir) whose entry names are compared.
//! - `managed_stacks`: `{"name": {"template": file in input, "parameters": {k: v}}}`,
//!   stacks a managed-stack deploy left (`ManagedStackSource` tag, evaluated outputs).
//! - `oidc_providers`: IAM OIDC identity provider ARNs the fake lists.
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
//!
//! M2 markers (they decide how a case counts, see [`report`]):
//! - `covers`: coverage tags of `coverage.json` this case exercises (`samconfig`,
//!   `profile`, `region` and `error` are also derived from the args and the result).
//! - `gap`: the case exercises a refused mode (`commands::REFUSED_MODES`) or a documented
//!   known difference (the value says which); it is expected to fail, does not count for
//!   the core-path reading and blocks the strict one.
//! - `help`: a `--help` text case, tracked separately (clap renders help, not click).
//! - `divergence`: an accepted difference (upstream crashes with a traceback); not counted.
//!   It needs `sam_rs_expect` (e.g. `{"exit_code": 1, "stderr": ""}`): sam-rs's own result
//!   must equal it key by key, so only the documented sam-rs behaviour is accepted.
//! - `hand_recorded`: expected.json is not oracle-recorded; the value is the re-record plan.
//!
//! Docker cases run outside the netns. Both sides always start the AWS fake and point
//! `AWS_ENDPOINT_URL` at it, so the STS call for `AWS::AccountId` (and any other call) reaches
//! the fake and never real AWS.
//!
//! Normalization (both sides): the work dir becomes `<CASE>`, the fake's address `<FAKE>`,
//! `samcli-deploy<digits>` `samcli-deploy<TS>`, and real-clock timestamps (within 16 h of
//! now) `<TIME shape offset Δ>` ([`normalize_times`]); seeded timestamps are compared as is.

#![allow(dead_code)]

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
    /// Counts toward a command's reading (not help, not an accepted divergence).
    pub fn counted(&self) -> bool {
        !self.help() && self.divergence().is_none()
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
    /// Python sam 1.174.1 through `sam_oracle.py` (`PYTHONPATH` = the upstream checkout).
    Python { upstream: PathBuf },
    /// The sam-rs binary.
    Rust { bin: PathBuf },
}

/// What a run produced, normalized.
pub fn run_case(case: &Case, side: &Side) -> Result<Value, String> {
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

    let fake = if case.flag("aws") || case.docker() {
        let f = fake_aws::FakeAws::start().map_err(|e| format!("fake: {e}"))?;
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
        Some(f)
    } else {
        None
    };

    let durable = match case.spec.get("durable") {
        Some(d) => Some(fake_durable::FakeDurable::start(d).map_err(|e| format!("fake: {e}"))?),
        None => None,
    };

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
                None if case.docker() => {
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
            c
        }
    };
    let port = if case.spec.get("server").is_some() {
        free_port().map_err(|e| format!("free port: {e}"))?
    } else {
        0
    };
    cmd.args(
        case.args()
            .iter()
            .map(|a| a.replace("<PORT>", &port.to_string())),
    );
    if let Some(d) = &durable {
        let port = case.spec["durable"]["port"]
            .as_str()
            .map_or_else(|| d.port().to_string(), str::to_owned);
        cmd.env("DURABLE_EXECUTIONS_EXTERNAL_EMULATOR_PORT", port);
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
    // The case's own environment wins (a case may point TMPDIR into its work dir).
    for (k, v) in case.spec["env"].as_object().into_iter().flatten() {
        // A case may move the app dir, but only into its own work dir.
        let app_dir_in_case =
            k == "__SAM_CLI_APP_DIR" && v.as_str().is_some_and(|v| v.starts_with("<CASE>"));
        if k.starts_with("AWS_") || k == "HOME" || (k == "__SAM_CLI_APP_DIR" && !app_dir_in_case) {
            return Err(format!("case env may not set {k}"));
        }
        let v = v
            .as_str()
            .unwrap_or("")
            .replace("<CASE>", &cwd.display().to_string())
            .replace("<ROOT>", &root.display().to_string())
            .replace("<UPSTREAM>", &upstream.display().to_string());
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
    let real_home = real_home_state();
    let mut child = cmd.spawn().map_err(|e| format!("spawn: {e}"))?;
    // The parent's copy of the write end goes with `cmd`.
    drop(cmd);
    {
        let mut stdin = child.stdin.take().expect("piped stdin");
        if let Some(s) = case.spec["stdin"].as_str() {
            let _ = stdin.write_all(s.as_bytes());
        }
    }
    let interrupter = case.spec["interrupt_after_ms"].as_u64().map(|ms| {
        let pid = child.id();
        let on = case.spec["interrupt_on"].as_str().map(str::to_owned);
        let fake = fake.clone();
        std::thread::spawn(move || interrupt(pid, ms, on.as_deref(), fake.as_ref()))
    });
    // `stdout_closed`: the child's stdout is the closed socket pair, nothing to capture.
    let stdout = child.stdout.take().map(capture);
    let stderr = capture(child.stderr.take().expect("piped stderr"));
    let responses = case
        .spec
        .get("server")
        .map(|server| drive_server(&mut child, port, server, &stderr.0));
    let status = child.wait().map_err(|e| e.to_string())?;
    let out = std::process::Output {
        status,
        stdout: stdout.map(Captured::join).unwrap_or_default(),
        stderr: stderr.join(),
    };
    if let Some(t) = interrupter {
        t.join()
            .map_err(|_| "interrupt thread panicked".to_owned())?
            .map_err(|e| format!("interrupt: {e}"))?;
    }
    // `server.count_containers`: Docker containers left behind that mount this case's work
    // dir (each side must remove all of its own). Counted, then removed.
    let containers_left = case.spec["server"]["count_containers"]
        .as_bool()
        .unwrap_or(false)
        .then(|| remove_case_containers(&root));
    let mut changed = real_home_changes(&real_home, &real_home_state());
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
    let norm = |s: &str| {
        let mut s = normalize(s, &root, endpoint.as_deref())
            .replace(&format!("127.0.0.1:{port}"), "127.0.0.1:<PORT>")
            .replace(&upstream_s, "<UPSTREAM>");
        for (re, to) in &extra {
            s = re.replace_all(&s, to.as_str()).into_owned();
        }
        if let Some(p) = &durable_port {
            s = s.replace(p.as_str(), "localhost:<DURABLE>");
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
        result["stderr"] = Value::String(norm(&String::from_utf8_lossy(&out.stderr)));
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
    // Only cases that asked for the fake record its state (Docker cases start it on the
    // Python side for safety alone).
    let mut trees = Map::new();
    for d in case.spec["tree"].as_array().into_iter().flatten() {
        let rel = d.as_str().unwrap_or("");
        trees.insert(rel.to_owned(), tree_digest(&cwd.join(rel)));
    }
    if !trees.is_empty() {
        result["tree"] = Value::Object(trees);
    }
    if let Some(f) = fake.as_ref().filter(|_| case.flag("aws")) {
        result["aws_state"] = json!({"objects": f.object_keys(), "stacks": f.stacks()});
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
    Ok(result)
}

/// case.json `interrupt_after_ms` (+ `interrupt_on`): Ctrl-C (SIGINT, to the child only) `ms`
/// after the start, or after the fake first logs a request line containing `on` (the
/// `cfn_requests` / `requests` line text, e.g. `CFN CreateStack`, `FilterLogEvents`), so the
/// interrupt lands at the same point on both sides however slow the start is. Nothing is
/// sent once the child has exited.
fn interrupt(
    pid: u32,
    ms: u64,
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
                return Err(format!("no request matching {on:?} within 600 s"));
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
    std::thread::sleep(std::time::Duration::from_millis(ms));
    if alive() {
        Command::new("kill")
            .args(["-INT", &pid.to_string()])
            .status()
            .map_err(|e| format!("kill: {e}"))?;
    }
    Ok(())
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

/// Count and force-remove the Docker containers (any state) with a mount under `root`.
fn remove_case_containers(root: &Path) -> usize {
    let ids = Command::new("docker")
        .args(["ps", "-aq", "--no-trunc"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let root = root.to_string_lossy().into_owned();
    let mut left = Vec::new();
    for id in ids.split_whitespace() {
        let mounts = Command::new("docker")
            .args([
                "inspect",
                "--format",
                "{{range .Mounts}}{{.Source}}\n{{end}}",
                id,
            ])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        if mounts.lines().any(|m| m.starts_with(&root)) {
            left.push(id.to_owned());
        }
    }
    for id in &left {
        let _ = Command::new("docker")
            .args(["rm", "-f", id])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    left.len()
}

fn free_port() -> std::io::Result<u16> {
    Ok(std::net::TcpListener::bind(("127.0.0.1", 0))?
        .local_addr()?
        .port())
}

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
    port: u16,
    server: &Value,
    stderr: &std::sync::Mutex<Vec<u8>>,
) -> Result<Vec<Value>, String> {
    use std::net::TcpStream;
    use std::time::{Duration, Instant};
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
    if up {
        // Let the server finish its startup banner before the first request.
        std::thread::sleep(Duration::from_millis(500));
        if signal_after.is_some() || on_stderr.is_some() {
            let ign = ignore.clone();
            let reqs = requests.clone();
            background = Some(std::thread::spawn(move || {
                for r in &reqs {
                    let _ = send_request(addr, port, r, request_timeout, &ign);
                }
            }));
        } else {
            for r in &requests {
                out.push(send_request(addr, port, r, request_timeout, &ignore)?);
            }
        }
    }
    if let Some(text) = on_stderr {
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
    if let Some(ms) = signal_after.filter(|_| on_stderr.is_some() || up) {
        std::thread::sleep(Duration::from_millis(ms));
    }
    let _ = Command::new("kill")
        .args([sig.as_str(), &child.id().to_string()])
        .status();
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
        let _ = child.kill();
    }
    if let Some(h) = background {
        let _ = h.join();
    }
    Ok(out)
}

/// One HTTP/1.1 request (`Connection: close`); the parsed response.
fn send_request(
    addr: std::net::SocketAddr,
    port: u16,
    r: &Value,
    timeout: u64,
    ignore: &[String],
) -> Result<Value, String> {
    use std::io::Read;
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
    let mut s = std::net::TcpStream::connect(addr).map_err(|e| format!("connect: {e}"))?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(timeout)))
        .ok();
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    let _ = s.read_to_end(&mut raw);
    Ok(parse_response(&raw, ignore))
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
fn real_home_state() -> BTreeMap<String, String> {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let mut out = BTreeMap::new();
    fn stat(p: &Path) -> Option<(std::fs::Metadata, String)> {
        let m = std::fs::symlink_metadata(p).ok()?;
        let mtime = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|t| t.as_nanos())
            .unwrap_or(0);
        let v = format!("{} {mtime}", m.len());
        Some((m, v))
    }
    fn walk(d: &Path, out: &mut BTreeMap<String, String>) {
        let Some((m, v)) = stat(d) else { return };
        out.insert(d.display().to_string(), v);
        if m.is_dir() {
            for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
                walk(&e.path(), out);
            }
        }
    }
    let names: Vec<String> = std::fs::read_dir(&home)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    for n in &names {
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

/// The guard's verdict: every watched path that appeared, went or changed.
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

pub fn normalize(s: &str, root: &Path, endpoint: Option<&str>) -> String {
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
    s = regex::Regex::new(r"samcli-deploy\d+")
        .expect("static regex")
        .replace_all(&s, "samcli-deploy<TS>")
        .into_owned();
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

#[cfg(test)]
mod time_tests {
    use super::normalize_times;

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

pub fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    let Ok(rd) = std::fs::read_dir(from) else {
        return Ok(());
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let target = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_tree(&e.path(), &target)?;
        } else {
            std::fs::copy(e.path(), target)?;
        }
    }
    Ok(())
}

/// Every difference between `expected` and `actual`, one line each.
pub fn diff(expected: &Value, actual: &Value) -> Vec<String> {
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
    if case.docker() && !docker {
        return Outcome::Skip("Docker case (run `make m2` with Docker)".into());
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

/// Whether a case's outcome is what its markers say: unmarked cases must pass; `gap`,
/// `help` and `divergence` cases are expected to fail (a passing one has a stale marker).
pub fn as_expected(case: &Case, outcome: &Outcome) -> Result<(), String> {
    let marked = case.gap().is_some() || case.help() || case.divergence().is_some();
    match (outcome, marked) {
        (Outcome::Fail(d), true) if d.first().is_some_and(|l| l.starts_with(DIVERGENCE_BROKEN)) => {
            Err(format!("{}: {}", case.id, d[0]))
        }
        (Outcome::Pass, false) | (Outcome::Fail(_), true) => Ok(()),
        (Outcome::Pass, true) => Err(format!(
            "{}: passes but is marked gap/help/divergence; remove the marker",
            case.id
        )),
        (Outcome::Fail(d), false) => Err(format!("{}:\n  {}", case.id, d.join("\n  "))),
        (Outcome::Skip(why), _) => Err(format!("{}: skipped: {why}", case.id)),
    }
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
/// `--help` cases and accepted divergences (upstream tracebacks) do not count; help is
/// reported on its own line.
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
    let (mut help_pass, mut help_total) = (0, 0);
    for leaf in leaves {
        let rs = by_cmd.get(leaf.name.as_str()).cloned().unwrap_or_default();
        for r in rs.iter().filter(|r| r.0.help()) {
            help_total += 1;
            help_pass += usize::from(r.1 == Outcome::Pass);
        }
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
                (_, _, _, true) => {}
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
    text.push_str(&format!(
        "HELP TEXT {help_pass} / {help_total} cases (tracked separately: clap renders --help)\n"
    ));
    text.push_str(&format!(
        "COMMANDS WORKING (strict) {strict} / {}\n",
        leaves.len()
    ));
    text.push_str(&format!("COMMANDS CORE PATH {core} / {}\n", leaves.len()));
    Reading { text, strict, core }
}
