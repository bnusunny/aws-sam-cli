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
//! - `seed`: JSON state of the fake's JSON services before the run, by signing name
//!   (`logs`, `xray`, `serverlessrepo`, `lambda`, `schemas`, `states`, `apigateway` (v1 and v2), `cloudcontrolapi`, `kinesis`, `sqs`), plus
//!   `cloudformation.physical.<LogicalId>` physical ids for stack resources.
//! - `requests`: compare the JSON services' requests (method, path, query, sorted body).
//! - `state`: JSON services whose end state is compared (`["schemas"]`).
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

pub fn cases_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/m2/cases")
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
}

/// Every case, sorted by id. The command is the leaf whose path joined with `-` is the
/// case's parent directory name (`local-invoke` -> `local invoke`).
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
                command: command_for(&gname),
                dir: c.path(),
                spec,
            });
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// The leaf whose path joined with `-` is the case group (`remote-test-event-list` ->
/// `remote test-event list`); otherwise the group with `-` read as spaces.
fn command_for(group: &str) -> String {
    sam_cli::spec::leaves()
        .find(|l| l.path.join("-") == group)
        .map(|l| l.path.join(" "))
        .unwrap_or_else(|| group.replace('-', " "))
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
        f.seed(&case.spec["seed"]);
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
    cmd.args(case.args());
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
    let out = child.wait_with_output().map_err(|e| e.to_string())?;

    let endpoint = fake.as_ref().map(|f| f.addr.to_string());
    let norm = |s: &str| normalize(s, &root, endpoint.as_deref());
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
    if let Some(f) = &fake {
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
    }
    Ok(result)
}

pub fn normalize(s: &str, root: &Path, endpoint: Option<&str>) -> String {
    let mut s = s.replace(&root.join("case").display().to_string(), "<CASE>");
    s = s.replace(&root.display().to_string(), "<ROOT>");
    if let Some(e) = endpoint {
        s = s.replace(e, "<FAKE>");
    }
    // Python `tempfile.NamedTemporaryFile()` names (`sam sync`'s packaged template).
    let tmp = std::env::temp_dir().display().to_string();
    let tmp_re = format!(
        r"{}/tmp[A-Za-z0-9_]{{8}}\b",
        regex::escape(tmp.trim_end_matches('/'))
    );
    s = regex::Regex::new(&tmp_re)
        .expect("temp dir regex")
        .replace_all(&s, "<TMPDIR>/tmp<RAND>")
        .into_owned();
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
    let mut by_cmd: BTreeMap<&str, Vec<&(Case, Outcome)>> = BTreeMap::new();
    for r in results {
        by_cmd.entry(r.0.command.as_str()).or_default().push(r);
    }
    let mut text = String::new();
    let mut working = 0;
    for (name, implemented) in leaves {
        let rs = by_cmd.get(name.as_str()).cloned().unwrap_or_default();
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
