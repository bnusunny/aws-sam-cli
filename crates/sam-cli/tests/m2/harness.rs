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
//!   image id on both sides; list their tags in `cleanup_images`).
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
//! - `setup_args`: command lines run before `args` in the same work dir, output discarded
//!   (a first `build --cached`, so the case's run hits the cache).
//!
//! Normalization (both sides): the work dir becomes `<CASE>`, the fake's address `<FAKE>`,
//! `samcli-deploy<digits>` `samcli-deploy<TS>`, timestamps `<TIME>`, the registry's
//! `<REGISTRY>`, v4 UUIDs (build graph keys, `.aws-sam/deps/<uuid>`) `<UUID>`,
//! `SAM_CONTAINER_ID: <64 hex>` `SAM_CONTAINER_ID: <ID>` and the image pull's progress dots
//! (`container image....`) `container image<DOTS>`. CPython's one-time `GetPassWarning` (a
//! warnings line naming the interpreter's `getpass.py`, printed when a hidden prompt reads a
//! non-terminal stdin) is dropped: it is the interpreter's, not sam's. Docker cases only (see
//! [`normalize_docker`]): image / container ids and digests, and the push progress block.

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
    if case.docker() {
        docker_preflight(case)?;
    }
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
        docker_cli(&["load", "-q", "-i", &p.display().to_string()])?;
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
    let subst = |s: String| match &registry {
        Some(r) => s.replace("<REGISTRY>", &r.addr),
        None => s,
    };

    let fake = if case.flag("aws") {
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
        if case.flag("sts_fails") {
            f.fail_sts();
        }
        if case.flag("signer_fails") {
            f.fail_signer();
        }
        Some(f)
    } else {
        None
    };

    // `setup_args`: command lines run first in the same work dir (output discarded), e.g. a
    // first `build --cached` so the case's own run finds the cache.
    let run = |args: &[String]| -> Result<std::process::Output, String> {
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
        cmd.args(args.iter().cloned().map(&subst));
        cmd.current_dir(&cwd);
        cmd.env("PATH", std::env::var("PATH").unwrap_or_default());
        cmd.env("HOME", &home);
        cmd.env("LANG", "C.UTF-8");
        cmd.env("SAM_CLI_TELEMETRY", "0");
        cmd.env("SAM_CLI_POLL_DELAY", "0.1");
        // Per-case environment (both sides). AWS_* is refused: credentials and endpoints are
        // set only by the harness and sam_oracle.py.
        for (k, v) in case.spec["env"].as_object().into_iter().flatten() {
            if k.starts_with("AWS_") {
                return Err(format!("case env may not set {k}"));
            }
            cmd.env(k, v.as_str().unwrap_or(""));
        }
        for k in ["DOCKER_HOST", "SAM_RS_RIE_DIR", "TMPDIR"] {
            if let Ok(v) = std::env::var(k) {
                cmd.env(k, v);
            }
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| format!("spawn: {e}"))?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        if let Some(s) = case.spec["stdin"].as_str() {
            let _ = stdin.write_all(s.as_bytes());
        }
        match case
            .spec
            .get("signal")
            .filter(|_| args == case.args().as_slice())
        {
            Some(sig) => wait_with_signal(child, sig, stdin),
            None => {
                drop(stdin);
                child.wait_with_output().map_err(|e| e.to_string())
            }
        }
    };
    for setup in case.spec["setup_args"].as_array().into_iter().flatten() {
        let a: Vec<String> = setup
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        run(&a)?;
    }
    let before = case
        .flag("check_leftovers")
        .then(|| docker_cli(&["ps", "-aq", "--no-trunc"]))
        .transpose()?;
    let out = run(&case.args())?;
    let leftovers = match &before {
        Some(b) => Some(leftovers(b, &cwd)?),
        None => None,
    };

    let endpoint = fake.as_ref().map(|f| f.addr.to_string());
    let reg_addr = registry.as_ref().map(|r| r.addr.clone());
    let docker = case.docker();
    let norm = |s: &str| {
        let mut s = normalize(s, &root, endpoint.as_deref());
        if let Some(a) = &reg_addr {
            s = s.replace(a.as_str(), "<REGISTRY>");
        }
        if docker {
            s = normalize_docker(&s);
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
    }
    if !files.is_empty() {
        result["files"] = Value::Object(files);
    }
    if let Some(f) = &fake {
        result["aws_state"] = json!({"objects": f.object_keys(), "stacks": f.stacks()});
        let jobs = f.signing_jobs();
        if !jobs.is_empty() {
            result["aws_state"]["signing_jobs"] = json!(jobs);
        }
        if case.flag("aws_access_keys") {
            result["aws_state"]["access_keys"] = json!(f.access_keys());
        }
    }
    if let Some(r) = &registry {
        result["registry"] = json!(r.contents());
    }
    if let Some(l) = leftovers {
        result["leftovers"] = l;
    }
    if let Some(spec) = case.spec.get("image_files") {
        result["image_files"] = image_files(spec)?;
    }
    drop(registry);
    drop(images);
    Ok(result)
}

/// Wait for `child`, sending `spec.sig` once its stdout or stderr contains `spec.after`.
/// `stdin` stays open until the child exits (a prompt waits instead of reading EOF).
fn wait_with_signal(
    mut child: std::process::Child,
    spec: &Value,
    stdin: std::process::ChildStdin,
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
                            .status();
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
            let _ = Command::new("kill").args(["-KILL", &pid]).status();
        });
    }
    let out_t = reader(Box::new(child.stdout.take().expect("piped stdout")));
    let err_t = reader(Box::new(child.stderr.take().expect("piped stderr")));
    let status = child.wait().map_err(|e| e.to_string())?;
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
        let mut child = Command::new("docker")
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
        let _ = child.wait();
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
    let real = |s: &str| s.contains("amazonaws.com");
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
    Ok(())
}

/// `docker` CLI on the host daemon (the harness's own container / image bookkeeping).
fn docker_cli(args: &[&str]) -> Result<String, String> {
    let out = Command::new("docker")
        .args(args)
        .stdin(Stdio::null())
        .output()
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
    s
}

pub fn normalize(s: &str, root: &Path, endpoint: Option<&str>) -> String {
    let mut s = s.replace(&root.join("case").display().to_string(), "<CASE>");
    s = s.replace(&root.display().to_string(), "<ROOT>");
    if let Some(e) = endpoint {
        s = s.replace(e, "<FAKE>");
    }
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
                _ => out.push(format!("{k}: expected {e} got {a}")),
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
