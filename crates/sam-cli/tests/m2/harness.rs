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
//! - `ignore_stderr`: stderr is not compared (debug logs, tool output).
//! - `stdin`: text fed to stdin (default: none, closed).
//! - `env`: extra environment variables for both sides (`AWS_*` refused).
//! - `aws_config`: a file in `input` that becomes `AWS_CONFIG_FILE` for the child on both
//!   sides (test profiles for `--profile` cases; `~/.aws` is never read).
//! - `aws_access_keys`: add the access key ids that signed requests to the fake's state.
//! - `sts_fails`: the fake's STS `GetCallerIdentity` fails instead of answering.
//! - `managed_stacks`: `{"name": {"template": file in input, "parameters": {k: v}}}`,
//!   stacks a managed-stack deploy left (`ManagedStackSource` tag, evaluated outputs).
//! - `oidc_providers`: IAM OIDC identity provider ARNs the fake lists.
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
//! - `hand_recorded`: expected.json is not oracle-recorded; the value is the re-record plan.
//!
//! Normalization (both sides): the work dir becomes `<CASE>`, the fake's address `<FAKE>`,
//! `samcli-deploy<digits>` `samcli-deploy<TS>`, and timestamps `<TIME>`.

#![allow(dead_code)]

#[path = "fake_aws.rs"]
pub mod fake_aws;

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
    /// The command path (`local invoke`).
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
/// the separator (`local-invoke` -> `local invoke`).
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
                command: gname.replace('-', " "),
                dir: c.path(),
                spec,
            });
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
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
    // A stable, resolved path: the work dir is what both sides print.
    let root = work.path().canonicalize().map_err(|e| e.to_string())?;
    let cwd = root.join("case");
    copy_tree(&case.dir.join("input"), &cwd).map_err(|e| format!("copy input: {e}"))?;
    let home = root.join("home");
    std::fs::create_dir_all(&home).map_err(|e| e.to_string())?;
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

    let fake = if case.flag("aws") {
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
        if case.flag("sts_fails") {
            f.fail_sts();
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

    let mut cmd = match side {
        Side::Python { upstream } => {
            let mut c = Command::new("python3");
            c.arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/m2/sam_oracle.py"));
            if let Some(f) = &fake {
                c.args(["--endpoint", &f.endpoint()]);
            }
            if let Some(cfg) = case.spec["aws_config"].as_str() {
                c.arg("--aws-config").arg(cwd.join(cfg));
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
            c.env("AWS_DEFAULT_REGION", "us-east-1");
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
    cmd.args(case.args());
    cmd.current_dir(&cwd);
    cmd.env("PATH", std::env::var("PATH").unwrap_or_default());
    // GlobalConfig.config_dir (`metadata.json`, the app-templates clone) is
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
    for k in ["DOCKER_HOST", "SAM_RS_RIE_DIR"] {
        if let Ok(v) = std::env::var(k) {
            cmd.env(k, v);
        }
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let real_home = real_home_state();
    let mut child = cmd.spawn().map_err(|e| format!("spawn: {e}"))?;
    {
        let mut stdin = child.stdin.take().expect("piped stdin");
        if let Some(s) = case.spec["stdin"].as_str() {
            let _ = stdin.write_all(s.as_bytes());
        }
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let changed = real_home_changes(&real_home, &real_home_state());
    if !changed.is_empty() {
        return Err(format!(
            "{}: the run changed the real HOME (it must stay untouched): {}",
            case.id,
            changed.join(", ")
        ));
    }

    let endpoint = fake.as_ref().map(|f| f.addr.to_string());
    let upstream_s = upstream.display().to_string();
    let norm =
        |s: &str| normalize(s, &root, endpoint.as_deref()).replace(&upstream_s, "<UPSTREAM>");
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
    }
    if !files.is_empty() {
        result["files"] = Value::Object(files);
    }
    let mut trees = Map::new();
    for d in case.spec["tree"].as_array().into_iter().flatten() {
        let rel = d.as_str().unwrap_or("");
        trees.insert(rel.to_owned(), tree_digest(&cwd.join(rel)));
    }
    if !trees.is_empty() {
        result["tree"] = Value::Object(trees);
    }
    if let Some(f) = &fake {
        result["aws_state"] = json!({"objects": f.object_keys(), "stacks": f.stacks()});
        if case.flag("aws_access_keys") {
            result["aws_state"]["access_keys"] = json!(f.access_keys());
        }
    }
    Ok(result)
}

/// What the real-HOME guard watches in the harness's own `$HOME` (both sides run with a temp
/// HOME, `__SAM_CLI_APP_DIR` and TMPDIR, so a run that touches any of it escaped):
/// - the entry names directly in `$HOME` and `~/.kiro` (an added or removed entry);
/// - every entry in `~/.aws-sam`, `~/.cookiecutters` and `~/.cookiecutter_replay`, with
///   size and mtime (the dirs sam init writes);
/// - the entry names directly in `~/.kiro/crew`, as `+name` (added entries only, ignoring
///   lock / temp / rotated-log names, which the crew's own processes churn).
///
/// Only stat'ed and listed, never read. shortcut: deeper levels of `~/.kiro` are not
/// walked, because other sessions write there all the time; upgrade to a mount-namespace
/// read-only HOME if a probe ever needs that.
fn real_home_state() -> BTreeMap<String, String> {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let mut out = BTreeMap::new();
    let names = |d: &Path| -> Vec<String> {
        std::fs::read_dir(d)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    };
    for d in [home.clone(), home.join(".kiro")] {
        for n in names(&d) {
            out.insert(d.join(n).display().to_string(), String::new());
        }
    }
    fn walk(d: &Path, out: &mut BTreeMap<String, String>) {
        let Ok(m) = std::fs::symlink_metadata(d) else {
            return;
        };
        let mtime = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|t| t.as_nanos())
            .unwrap_or(0);
        out.insert(d.display().to_string(), format!("{} {mtime}", m.len()));
        if m.is_dir() {
            for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
                walk(&e.path(), out);
            }
        }
    }
    for d in [".aws-sam", ".cookiecutters", ".cookiecutter_replay"] {
        walk(&home.join(d), &mut out);
    }
    let crew = home.join(".kiro/crew");
    for n in names(&crew) {
        let churn = n.ends_with(".lock")
            || n.contains(".tmp")
            || n.ends_with(".pid")
            || n.rsplit('.')
                .next()
                .is_some_and(|x| x.parse::<u32>().is_ok());
        if !churn {
            out.insert(format!("+{}", crew.join(n).display()), String::new());
        }
    }
    out
}

/// The guard's verdict: every watched path that appeared, went or changed (`~/.kiro/crew`
/// entries only count when they appeared).
fn real_home_changes(
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut out = Vec::new();
    for (k, v) in after {
        match before.get(k) {
            None => out.push(format!("{} appeared", k.trim_start_matches('+'))),
            Some(b) if b != v => out.push(format!("{k} changed")),
            _ => {}
        }
    }
    for k in before.keys() {
        if !after.contains_key(k) && !k.starts_with('+') {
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
    let res = [
        (r"samcli-deploy\d+", "samcli-deploy<TS>"),
        (
            r"\d{4}-\d{2}-\d{2}[ T]\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:?\d{2})?",
            "<TIME>",
        ),
    ];
    for (re, to) in res {
        s = regex::Regex::new(re)
            .expect("static regex")
            .replace_all(&s, to)
            .into_owned();
    }
    s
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
    let expected: Value = serde_json::from_str(&text).expect("expected.json parses");
    match run_case(case, &Side::Rust { bin: bin.into() }) {
        Ok(actual) => {
            let d = diff(&expected, &actual);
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
