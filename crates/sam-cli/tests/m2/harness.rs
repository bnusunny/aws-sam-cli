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
//! - `server`: the command is a long-running server (`local start-api`, `start-lambda`).
//!   `<PORT>` in `args` becomes a free 127.0.0.1 port; once the port accepts connections
//!   the harness sends `server.requests` in order (`{"method", "path", "headers", "body"}`,
//!   HTTP/1.1 with `Connection: close`), then SIGINT, and records every response's status,
//!   headers (lower-cased names, sorted; `Date`, `Server` and `server.ignore_headers`
//!   dropped) and body under `responses`. `server.ready_timeout` (seconds, default 120).
//! - `normalize`: extra `[regex, replacement]` pairs applied on both sides (request ids,
//!   epoch times in echoed events).
//! - `durable`: start the 127.0.0.1 durable-emulator fake (`fake_durable.rs`, state from this
//!   key) and point `DURABLE_EXECUTIONS_EXTERNAL_EMULATOR_PORT` at it on both sides (`port`
//!   overrides the value); its received requests are compared as `durable_requests`.
//!
//! Docker cases run outside the netns. On the Python side they always start the AWS fake
//! and point `AWS_ENDPOINT_URL` at it, so a call Python sam makes on its own (STS for
//! `AWS::AccountId`) reaches the fake and never real AWS.
//!
//! Normalization (both sides): the work dir becomes `<CASE>`, the fake's address `<FAKE>`,
//! `samcli-deploy<digits>` `samcli-deploy<TS>`, and timestamps `<TIME>`.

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

pub fn cases_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/m2/cases")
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
    // A stable, resolved path: the work dir is what both sides print.
    let root = work.path().canonicalize().map_err(|e| e.to_string())?;
    let cwd = root.join("case");
    copy_tree(&case.dir.join("input"), &cwd).map_err(|e| format!("copy input: {e}"))?;
    let home = root.join("home");
    std::fs::create_dir_all(&home).map_err(|e| e.to_string())?;

    let python = matches!(side, Side::Python { .. });
    let fake = if case.flag("aws") || (python && case.docker()) {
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
            if let Some(f) = &fake {
                c.args(["--endpoint", &f.endpoint()]);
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
            c.env("AWS_CONFIG_FILE", "/dev/null");
            c.env("AWS_SHARED_CREDENTIALS_FILE", "/dev/null");
            c.env("AWS_EC2_METADATA_DISABLED", "true");
            if let Some(f) = &fake {
                c.env("AWS_ENDPOINT_URL", f.endpoint());
            }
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
    cmd.env("HOME", &home);
    cmd.env("LANG", "C.UTF-8");
    cmd.env("SAM_CLI_TELEMETRY", "0");
    cmd.env("SAM_CLI_POLL_DELAY", "0.1");
    for k in ["DOCKER_HOST", "SAM_RS_RIE_DIR", "TMPDIR"] {
        if let Ok(v) = std::env::var(k) {
            cmd.env(k, v);
        }
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("spawn: {e}"))?;
    {
        let mut stdin = child.stdin.take().expect("piped stdin");
        if let Some(s) = case.spec["stdin"].as_str() {
            let _ = stdin.write_all(s.as_bytes());
        }
    }
    let responses = case
        .spec
        .get("server")
        .map(|server| drive_server(&mut child, port, server));
    let out = child.wait_with_output().map_err(|e| e.to_string())?;

    let endpoint = fake.as_ref().map(|f| f.addr.to_string());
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
    let norm = |s: &str| {
        let mut s = normalize(s, &root, endpoint.as_deref())
            .replace(&format!("127.0.0.1:{port}"), "127.0.0.1:<PORT>");
        for (re, to) in &extra {
            s = re.replace_all(&s, to.as_str()).into_owned();
        }
        if let Some(p) = &durable_port {
            s = s.replace(p.as_str(), "localhost:<DURABLE>");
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
    }
    if !files.is_empty() {
        result["files"] = Value::Object(files);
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
    if let Some(f) = fake.as_ref().filter(|_| case.flag("aws")) {
        result["aws_state"] = json!({"objects": f.object_keys(), "stacks": f.stacks()});
    }
    if let Some(d) = &durable {
        result["durable_requests"] = Value::Array(d.requests());
    }
    Ok(result)
}

fn free_port() -> std::io::Result<u16> {
    Ok(std::net::TcpListener::bind(("127.0.0.1", 0))?
        .local_addr()?
        .port())
}

/// Wait for the server's port, send the case's requests, then SIGINT the server. A server
/// that exits before its port opens yields an empty list (its stderr says why).
fn drive_server(
    child: &mut std::process::Child,
    port: u16,
    server: &Value,
) -> Result<Vec<Value>, String> {
    use std::io::Read;
    use std::net::TcpStream;
    use std::time::{Duration, Instant};
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let timeout = Duration::from_secs(server["ready_timeout"].as_u64().unwrap_or(120));
    let start = Instant::now();
    let mut up = false;
    while start.elapsed() < timeout {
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
    if up {
        // Let the server finish its startup banner before the first request.
        std::thread::sleep(Duration::from_millis(500));
        for r in server["requests"].as_array().into_iter().flatten() {
            let method = r["method"].as_str().unwrap_or("GET");
            let path = r["path"].as_str().unwrap_or("/");
            let body = r["body"].as_str().unwrap_or("");
            let mut req = format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n"
            );
            for (k, v) in r["headers"].as_object().into_iter().flatten() {
                req.push_str(&format!("{k}: {}\r\n", v.as_str().unwrap_or("")));
            }
            if !body.is_empty() || matches!(method, "POST" | "PUT" | "PATCH") {
                req.push_str(&format!("Content-Length: {}\r\n", body.len()));
            }
            req.push_str("\r\n");
            req.push_str(body);
            let mut s = TcpStream::connect(addr).map_err(|e| format!("connect: {e}"))?;
            s.set_read_timeout(Some(Duration::from_secs(
                server["request_timeout"].as_u64().unwrap_or(120),
            )))
            .ok();
            s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
            let mut raw = Vec::new();
            let _ = s.read_to_end(&mut raw);
            out.push(parse_response(&raw, &ignore));
        }
    }
    let _ = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status();
    let stop = Instant::now();
    while stop.elapsed() < Duration::from_secs(30) {
        if child.try_wait().map_err(|e| e.to_string())?.is_some() {
            return Ok(out);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    Ok(out)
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
                    out.push(format!("    expected[{i}]: {:?}", el.get(i)));
                    out.push(format!("    actual  [{i}]: {:?}", al.get(i)));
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
            if std::env::var_os("M2_SHOW_ACTUAL").is_some() {
                eprintln!("{}: {actual:#}", case.id);
            }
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

/// The M2 report: per command, its cases, and `COMMANDS WORKING n / 37`. A command works
/// when it is implemented, has at least one case, and every case passed (none skipped).
pub fn report(leaves: &[(String, bool)], results: &[(Case, Outcome)]) -> (String, usize) {
    // Keyed by the case directory (`local-start-lambda`): a leaf's own `-` (start-lambda)
    // makes the space-separated `Case::command` ambiguous.
    let mut by_cmd: BTreeMap<&str, Vec<&(Case, Outcome)>> = BTreeMap::new();
    for r in results {
        let group = r.0.id.split('/').next().unwrap_or("");
        by_cmd.entry(group).or_default().push(r);
    }
    let mut text = String::new();
    let mut working = 0;
    for (name, implemented) in leaves {
        let rs = by_cmd
            .get(name.replace(' ', "-").as_str())
            .cloned()
            .unwrap_or_default();
        let pass = rs.iter().filter(|r| r.1 == Outcome::Pass).count();
        let skip = rs
            .iter()
            .filter(|r| matches!(r.1, Outcome::Skip(_)))
            .count();
        let ok = *implemented && !rs.is_empty() && pass == rs.len();
        if ok {
            working += 1;
        }
        let status = if ok {
            "WORKING"
        } else if !implemented {
            "not implemented"
        } else if rs.is_empty() {
            "no cases"
        } else if skip > 0 && pass + skip == rs.len() {
            "skipped"
        } else {
            "FAILING"
        };
        text.push_str(&format!(
            "  sam {name:<28} {status:<16} cases {pass}/{}{}\n",
            rs.len(),
            if skip > 0 {
                format!(" ({skip} skipped)")
            } else {
                String::new()
            }
        ));
        for r in &rs {
            match &r.1 {
                Outcome::Pass => {}
                Outcome::Skip(why) => text.push_str(&format!("      SKIP {}: {why}\n", r.0.id)),
                Outcome::Fail(d) => {
                    text.push_str(&format!("      FAIL {}\n", r.0.id));
                    for l in d {
                        text.push_str(&format!("        {l}\n"));
                    }
                }
            }
        }
    }
    text.push_str(&format!("COMMANDS WORKING {working} / {}\n", leaves.len()));
    (text, working)
}
