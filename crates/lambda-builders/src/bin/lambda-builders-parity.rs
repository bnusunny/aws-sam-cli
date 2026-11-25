//! M3 parity harness: build upstream's integration-test projects with the Python reference
//! (`lambda-builders` JSON-RPC console script from aws-lambda-builders, the same entry point
//! `sam build --use-container` uses) and with this crate (the same JSON request through
//! [`lambda_builders::rpc::handle_request`], in process), then compare the resulting trees.
//!
//! ```text
//! cargo run -p lambda-builders --bin lambda-builders-parity -- \
//!     --upstream <aws-lambda-builders checkout> [--python-builder <path>] [--only <case-substring>] [--keep]
//! ```
//!
//! For every case both sides get a fresh copy of the workflow's `testdata` directory and their own
//! artifacts/scratch/dependencies dirs. Compared: success vs error code (and the error message with
//! the side's root replaced by `<ROOT>`), and the artifacts dir, dependencies dir and the testdata
//! copy (in-source side effects) as trees: same relative paths (raw `OsString` names) and entry
//! kinds, permission bits of files and dirs, raw symlink text with the root normalised, and
//! byte-identical file content after replacing embedded roots on the raw bytes; native binaries
//! (`*.so`, `*.so.N`, `*.dylib`) by size and mode only. The Python process's exit code is compared
//! with the one the Rust binary would exit with. Scratch is not compared (downloads, tarballs).
//! The dependencies dir is not pre-created.
//! A workflow MATCHES when all of its cases match.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::hash::{DefaultHasher, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

use lambda_builders::utils::{copytree, listdir_os, which};

#[derive(Clone, Copy, PartialEq)]
enum Deps {
    None,
    /// download into dependencies_dir
    Download,
    /// download into dependencies_dir, wipe artifacts, rebuild with download_dependencies=false
    Reuse,
}

#[derive(Clone)]
struct Case {
    workflow: &'static str,
    name: String,
    /// testdata dir under tests/integration/workflows
    testdata: &'static str,
    language: &'static str,
    dependency_manager: &'static str,
    /// source dir relative to the testdata copy
    source: String,
    /// manifest relative to the testdata copy
    manifest: String,
    runtime: &'static str,
    architecture: &'static str,
    build_in_source: Option<bool>,
    deps: Deps,
    combine: bool,
    layer: bool,
    flags: Vec<&'static str>,
    options: Option<Value>,
    env: Vec<(&'static str, &'static str)>,
    /// prepare the testdata copy before building
    setup: Option<fn(&Path)>,
}

impl Case {
    fn new(
        workflow: &'static str,
        name: &str,
        testdata: &'static str,
        lang: &'static str,
        dm: &'static str,
        runtime: &'static str,
    ) -> Self {
        Self {
            workflow,
            name: name.to_string(),
            testdata,
            language: lang,
            dependency_manager: dm,
            source: String::new(),
            manifest: String::new(),
            runtime,
            architecture: "x86_64",
            build_in_source: None,
            deps: Deps::None,
            combine: true,
            layer: false,
            flags: vec![],
            options: None,
            env: vec![],
            setup: None,
        }
    }
    fn src(mut self, source: &str, manifest: &str) -> Self {
        self.source = source.into();
        self.manifest = manifest.into();
        self
    }
    fn in_source(mut self) -> Self {
        self.build_in_source = Some(true);
        self
    }
    fn deps(mut self, d: Deps) -> Self {
        self.deps = d;
        self
    }
    fn flags(mut self, f: &[&'static str]) -> Self {
        self.flags = f.to_vec();
        self
    }
}

const PIP_RT: &str = "python3.12";
const NODE_RT: &str = "nodejs24.x";

fn write_local_requirements(root: &Path) {
    let dir = root.join("local-dependencies");
    fs::write(dir.join("requirements.txt"), dir.display().to_string()).expect("write requirements");
}

/// npm-deps with a dependency that installs `node_modules/.bin` links.
fn npm_bin_dependency(root: &Path) {
    let manifest = root.join("npm-deps/package.json");
    let text = fs::read_to_string(&manifest).expect("read package.json");
    let text = text.replace(
        r#""minimal-request-promise": "*""#,
        r#""minimal-request-promise": "*", "semver": "7.6.3""#,
    );
    fs::write(&manifest, text).expect("write package.json");
}

fn npm_install_monorepo(root: &Path) {
    let st = Command::new("npm")
        .args(["install", "--silent", "--no-audit", "--no-fund"])
        .current_dir(root.join("workspaces-monorepo"))
        .status()
        .expect("npm install");
    assert!(st.success(), "monorepo npm install failed");
}

fn cases() -> Vec<Case> {
    let pip = |name: &str, req: &str| {
        Case::new(
            "PythonPipBuilder",
            name,
            "python_pip/testdata",
            "python",
            "pip",
            PIP_RT,
        )
        .src("", req)
    };
    let mut v = vec![
        pip("numpy", "requirements-numpy.txt"),
        {
            let mut c = pip("numpy-arm64", "requirements-numpy.txt");
            c.architecture = "arm64";
            c
        },
        pip("wrapt-sdist", "requirements-wrapt.txt"),
        pip("inflate-no-binary", "requirements-inflate.txt"),
        pip("invalid-requirement", "requirements-invalid.txt"),
        pip("no-manifest", "requirements-missing.txt"),
        {
            let mut c = pip("local-dependencies", "local-dependencies/requirements.txt");
            c.source = "local-dependencies".into();
            c.setup = Some(write_local_requirements);
            c
        },
        pip("numpy-deps-dir", "requirements-numpy.txt").deps(Deps::Download),
        pip("numpy-deps-dir-reuse", "requirements-numpy.txt").deps(Deps::Reuse),
        {
            let mut c =
                pip("numpy-deps-dir-no-combine", "requirements-numpy.txt").deps(Deps::Download);
            c.combine = false;
            c
        },
        {
            let mut c = pip("wrapt-layer-build-performance", "requirements-wrapt.txt")
                .deps(Deps::Download)
                .flags(&["experimentalBuildPerformance"]);
            c.layer = true;
            c
        },
        {
            let mut c = pip("wrapt-parent-packages", "requirements-wrapt.txt");
            c.options = Some(json!({"parent_python_packages": "a.b"}));
            c
        },
    ];

    let npm = |name: &str, project: &str| {
        Case::new(
            "NodejsNpmBuilder",
            name,
            "nodejs_npm/testdata",
            "nodejs",
            "npm",
            NODE_RT,
        )
        .src(project, &format!("{project}/package.json"))
    };
    for p in [
        "broken-deps",
        "empty-test-script",
        "excluded-files",
        "no-deps",
        "no-manifest",
        "npm-deps",
        "npm-deps-with-lockfile",
        "npm-deps-with-v1-lockfile",
        "npmrc",
        "package-lock",
        "package-lock-and-shrinkwrap",
        "shrinkwrap",
        "test-script-to-create-file",
    ] {
        v.push(npm(p, p));
    }
    v.extend([
        {
            let mut c = npm(
                "test-script-to-create-file+SAM_NPM_RUN_TEST_WITH_BUILD",
                "test-script-to-create-file",
            );
            c.env = vec![("SAM_NPM_RUN_TEST_WITH_BUILD", "true")];
            c
        },
        npm("manifest-outside-root", "x").src(
            "manifest-outside-root/src",
            "manifest-outside-root/manifest/package.json",
        ),
        npm("manifest-outside-root+deps-dir-reuse", "x")
            .src(
                "manifest-outside-root/src",
                "manifest-outside-root/manifest/package.json",
            )
            .deps(Deps::Reuse),
        npm("manifest-outside-root-with-local-dependency+in-source", "x")
            .src(
                "manifest-outside-root-with-local-dependency/src",
                "manifest-outside-root-with-local-dependency/manifest/package.json",
            )
            .in_source(),
        npm("with-local-dependency+in-source", "with-local-dependency").in_source(),
        npm(
            "with-local-dependency-and-lockfile+in-source+monorepo-flag",
            "with-local-dependency-and-lockfile",
        )
        .in_source()
        .flags(&["experimentalNodejsMonorepo"]),
        npm("npm-deps+in-source", "npm-deps").in_source(),
        npm(
            "npm-deps-with-lockfile+in-source+monorepo-flag",
            "npm-deps-with-lockfile",
        )
        .in_source()
        .flags(&["experimentalNodejsMonorepo"]),
        npm("npm-deps+deps-dir", "npm-deps").deps(Deps::Download),
        npm("npm-deps+deps-dir-reuse", "npm-deps").deps(Deps::Reuse),
        {
            // H1: `.bin` links moved into a dependencies dir that does not exist yet.
            let mut c = npm("npm-bin-links+deps-dir-no-combine", "npm-deps").deps(Deps::Download);
            c.combine = false;
            c.setup = Some(npm_bin_dependency);
            c
        },
        {
            let mut c = npm("npm-deps+deps-dir-no-combine", "npm-deps").deps(Deps::Download);
            c.combine = false;
            c
        },
        npm("npm-deps+in-source+deps-dir-reuse", "npm-deps")
            .in_source()
            .deps(Deps::Reuse),
        {
            let mut c = npm("package-lock+use_npm_ci", "package-lock");
            c.options = Some(json!({"use_npm_ci": true}));
            c
        },
        {
            let mut c = npm("workspaces-monorepo+in-source+monorepo-flag", "x")
                .src(
                    "workspaces-monorepo/endpoints/fn",
                    "workspaces-monorepo/endpoints/fn/package.json",
                )
                .in_source()
                .flags(&["experimentalNodejsMonorepo"]);
            c.setup = Some(npm_install_monorepo);
            c
        },
    ]);
    v
}

struct Side {
    root: PathBuf,
}

impl Side {
    fn testdata(&self) -> PathBuf {
        self.root.join("testdata")
    }
    fn artifacts(&self) -> PathBuf {
        self.root.join("artifacts")
    }
    fn scratch(&self) -> PathBuf {
        self.root.join("scratch")
    }
    fn deps(&self) -> PathBuf {
        self.root.join("deps")
    }
}

fn request(case: &Case, side: &Side, download: bool) -> String {
    let td = side.testdata();
    let s = |p: PathBuf| p.display().to_string();
    let mut params = json!({
        "__protocol_version": "0.3",
        "capability": {"language": case.language, "dependency_manager": case.dependency_manager, "application_framework": null},
        "source_dir": s(if case.source.is_empty() { td.clone() } else { td.join(&case.source) }),
        "artifacts_dir": s(side.artifacts()),
        "scratch_dir": s(side.scratch()),
        "manifest_path": s(td.join(&case.manifest)),
        "runtime": case.runtime,
        "optimizations": {},
        "options": case.options.clone().unwrap_or(json!({})),
        "architecture": case.architecture,
        "is_building_layer": case.layer,
        "experimental_flags": case.flags,
        "download_dependencies": download,
        "combine_dependencies": case.combine,
    });
    if let Some(b) = case.build_in_source {
        params["build_in_source"] = json!(b);
    }
    if case.deps != Deps::None {
        params["dependencies_dir"] = json!(s(side.deps()));
    }
    json!({"jsonschema": "2.0", "id": 1, "method": "LambdaBuilder.build", "params": params})
        .to_string()
}

/// (process exit code, error code or 0, message)
type Outcome = (i32, i64, String);

/// Volatile parts of error messages: npm's timestamped debug-log path.
fn normalise_message(m: &str) -> String {
    let re = regex::Regex::new(r"_logs/[0-9T_:.Z-]+-debug-[0-9]+\.log").expect("regex");
    re.replace_all(m, "_logs/<TS>-debug.log").into_owned()
}

fn outcome((resp, exit): (String, i32), root: &Path) -> Outcome {
    let v: Value = serde_json::from_str(resp.trim())
        .unwrap_or_else(|_| json!({"error": {"code": -1, "message": resp}}));
    match v.get("error") {
        Some(e) => (
            exit,
            e["code"].as_i64().unwrap_or(-1),
            normalise_message(
                &e["message"]
                    .as_str()
                    .unwrap_or("")
                    .replace(&root.display().to_string(), "<ROOT>"),
            ),
        ),
        None => (exit, 0, String::new()),
    }
}

fn run_python(py: &Path, req: &str, env: &[(&str, &str)]) -> (String, i32) {
    let mut child = Command::new(py)
        .envs(env.iter().copied())
        .env("LAMBDA_BUILDERS_LOG_LEVEL", "40")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn python lambda-builders");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(req.as_bytes())
        .expect("write request");
    let out = child.wait_with_output().expect("python lambda-builders");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

/// In process; the exit code is the one `bin/lambda-builders` exits with.
fn run_rust(req: &str, env: &[(&str, &str)]) -> (String, i32) {
    for (k, v) in env {
        std::env::set_var(k, v);
    }
    let resp = lambda_builders::rpc::handle_request(req);
    for (k, _) in env {
        std::env::remove_var(k);
    }
    resp
}

#[derive(Debug, PartialEq)]
enum Entry {
    /// permission bits (`st_mode & 0o7777`)
    Dir(u32),
    /// content hash, permission bits
    File(u64, u32),
    /// size, permission bits
    Native(u64, u32),
    /// raw link text, root replaced
    Link(String),
}

/// `*.so`, `*.so.N…`, `*.dylib`: built native code is compared by size only.
fn is_native(name: &str) -> bool {
    let re = regex::Regex::new(r"\.so(\.|$)").expect("regex");
    re.is_match(name) || name.ends_with(".dylib")
}

/// A wheel's `RECORD` hashes its native files, which a C build does not reproduce byte for byte:
/// keep path and size for those lines, as native files themselves are compared by size.
fn normalise_record(record: &str) -> String {
    record
        .lines()
        .map(|l| {
            let mut f: Vec<&str> = l.split(',').collect();
            if f.len() == 3 && is_native(f[0]) {
                f[1] = "<native-hash>";
            }
            f.join(",")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Replace every occurrence of `from` in raw bytes.
fn replace_bytes(data: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    if from.is_empty() {
        return data.to_vec();
    }
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if data[i..].starts_with(from) {
            out.extend_from_slice(to);
            i += from.len();
        } else {
            out.push(data[i]);
            i += 1;
        }
    }
    out
}

#[cfg(unix)]
fn mode(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn mode(meta: &fs::Metadata) -> u32 {
    meta.permissions().readonly() as u32
}

#[cfg(unix)]
fn os_bytes(s: &std::ffi::OsStr) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    s.as_bytes().to_vec()
}

#[cfg(not(unix))]
fn os_bytes(s: &std::ffi::OsStr) -> Vec<u8> {
    s.to_string_lossy().into_owned().into_bytes()
}

/// A tree entry's key: the name itself, or its escaped bytes when it is not UTF-8.
fn key_name(n: &std::ffi::OsStr) -> String {
    match n.to_str() {
        Some(s) => s.to_string(),
        None => format!("{:?}", String::from_utf8_lossy(&os_bytes(n)).escape_debug()),
    }
}

fn snapshot(dir: &Path, root: &Path, out: &mut BTreeMap<String, Entry>, prefix: &str) {
    let Ok(mut names) = listdir_os(dir) else {
        return;
    };
    names.sort();
    let root_b = os_bytes(root.as_os_str());
    for n in names {
        let p = dir.join(&n);
        let name = key_name(&n);
        let rel = format!("{prefix}{name}");
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            let t = fs::read_link(&p)
                .map(|t| os_bytes(t.as_os_str()))
                .unwrap_or_default();
            let t = replace_bytes(&t, &root_b, b"<ROOT>");
            out.insert(rel, Entry::Link(String::from_utf8_lossy(&t).into_owned()));
        } else if meta.is_dir() {
            out.insert(rel.clone(), Entry::Dir(mode(&meta)));
            snapshot(&p, root, out, &format!("{rel}/"));
        } else {
            let bytes = fs::read(&p).unwrap_or_default();
            if is_native(&name) {
                out.insert(rel, Entry::Native(bytes.len() as u64, mode(&meta)));
            } else {
                let mut norm = replace_bytes(&bytes, &root_b, b"<ROOT>");
                if name == "RECORD" && prefix.contains(".dist-info/") {
                    if let Ok(text) = std::str::from_utf8(&norm) {
                        norm = normalise_record(text).into_bytes();
                    }
                }
                let mut h = DefaultHasher::new();
                h.write(&norm);
                out.insert(rel, Entry::File(h.finish(), mode(&meta)));
            }
        }
    }
}

fn snapshots(side: &Side) -> BTreeMap<String, Entry> {
    let mut m = BTreeMap::new();
    for (label, d) in [
        ("artifacts", side.artifacts()),
        ("deps", side.deps()),
        ("testdata", side.testdata()),
    ] {
        snapshot(&d, &side.root, &mut m, &format!("{label}/"));
    }
    m
}

fn prepare(side: &Side, case: &Case, upstream: &Path) {
    let _ = fs::remove_dir_all(&side.root);
    let src = upstream
        .join("tests/integration/workflows")
        .join(case.testdata);
    copytree(&src, &side.testdata(), &[], true).expect("copy testdata");
    // The dependencies dir is NOT pre-created: SAM does not create `.aws-sam/deps/<uuid>` before
    // the first build, and creating it here hides the rename-fails fallback of MoveDependencies.
    for d in [side.artifacts(), side.scratch()] {
        fs::create_dir_all(d).expect("mkdir");
    }
    if let Some(f) = case.setup {
        f(&side.testdata());
    }
}

fn build(side: &Side, case: &Case, run: &dyn Fn(&str) -> (String, i32)) -> Outcome {
    let first = outcome(run(&request(case, side, true)), &side.root);
    if case.deps != Deps::Reuse || first.1 != 0 {
        return first;
    }
    let _ = fs::remove_dir_all(side.artifacts());
    fs::create_dir_all(side.artifacts()).expect("mkdir");
    outcome(run(&request(case, side, false)), &side.root)
}

fn find_python_builder(explicit: Option<PathBuf>, scratch: &Path) -> PathBuf {
    if let Some(p) = explicit {
        return p;
    }
    if let Some(p) = which("lambda-builders", &[]).into_iter().next() {
        return p;
    }
    // Not installed: install the reference into a scratch venv.
    let venv = scratch.join("venv");
    eprintln!(
        "lambda-builders not on PATH; installing aws-lambda-builders==1.71.0 into {}",
        venv.display()
    );
    assert!(Command::new("python3")
        .args(["-m", "venv"])
        .arg(&venv)
        .status()
        .expect("venv")
        .success());
    assert!(Command::new(venv.join("bin/pip"))
        .args([
            "install",
            "-q",
            "aws-lambda-builders==1.71.0",
            "setuptools",
            "wheel"
        ])
        .status()
        .expect("pip install")
        .success());
    venv.join("bin/lambda-builders")
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut upstream = None;
    let mut python = None;
    let mut only: Option<String> = None;
    let mut keep = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--upstream" => upstream = args.next().map(PathBuf::from),
            "--python-builder" => python = args.next().map(PathBuf::from),
            "--only" => only = args.next(),
            "--keep" => keep = true,
            other => panic!("unknown argument {other}"),
        }
    }
    let upstream = upstream.expect("--upstream <aws-lambda-builders checkout> is required");
    let work = std::env::var_os("KIROCREW_SCRATCH")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("lb-parity");
    fs::create_dir_all(&work).expect("work dir");
    let py = find_python_builder(python, &work);
    println!("reference: {}", py.display());

    let mut per_workflow: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    let mut projects: BTreeMap<(&str, String), bool> = BTreeMap::new();
    let mut diffs: Vec<String> = Vec::new();
    for case in cases() {
        if only
            .as_ref()
            .is_some_and(|o| !case.name.contains(o.as_str()) && !case.workflow.contains(o.as_str()))
        {
            continue;
        }
        let dir = work.join(case.name.replace(['+', '/'], "_"));
        let (pys, rss) = (
            Side {
                root: dir.join("py"),
            },
            Side {
                root: dir.join("rs"),
            },
        );
        prepare(&pys, &case, &upstream);
        prepare(&rss, &case, &upstream);
        let po = build(&pys, &case, &|r| run_python(&py, r, &case.env));
        let ro = build(&rss, &case, &|r| run_rust(r, &case.env));
        let (ps, rs) = (snapshots(&pys), snapshots(&rss));
        let mut problems = Vec::new();
        if po != ro {
            problems.push(format!("outcome: python={po:?} rust={ro:?}"));
        }
        let keys: BTreeSet<&String> = ps.keys().chain(rs.keys()).collect();
        for k in keys {
            match (ps.get(k), rs.get(k)) {
                (Some(a), Some(b)) if a == b => {}
                (a, b) => problems.push(format!("{k}: python={a:?} rust={b:?}")),
            }
        }
        let ok = problems.is_empty();
        let status = if ok { "MATCH" } else { "DIFF " };
        let files = ps.keys().filter(|k| k.starts_with("artifacts/")).count();
        let result = if po.1 == 0 {
            "built".to_string()
        } else {
            format!("error {}", po.1)
        };
        println!(
            "{status} {:<18} {:<60} ({result}, {files} artifact entries)",
            case.workflow, case.name
        );
        for p in problems.iter().take(15) {
            println!("        {p}");
            diffs.push(format!("{}: {p}", case.name));
        }
        if problems.len() > 15 {
            println!("        ... {} more", problems.len() - 15);
        }
        let e = per_workflow.entry(case.workflow).or_default();
        e.0 += ok as usize;
        e.1 += 1;
        let project = case.manifest.split('/').next().unwrap_or("").to_string();
        let pk = (
            case.workflow,
            if case.workflow == "PythonPipBuilder" {
                case.manifest.clone()
            } else {
                project
            },
        );
        let prev = projects.get(&pk).copied().unwrap_or(true);
        projects.insert(pk, prev && ok);
        if ok && !keep {
            let _ = fs::remove_dir_all(&dir);
        }
    }
    println!();
    let mut matched = 0;
    for (wf, (ok, total)) in &per_workflow {
        let m = ok == total;
        matched += m as usize;
        println!(
            "{wf:<18} cases {ok}/{total} {}",
            if m { "MATCHED" } else { "DIFFERS" }
        );
    }
    let pm = projects.values().filter(|v| **v).count();
    println!("PROJECTS MATCHED {pm} / {}", projects.len());
    println!("WORKFLOWS MATCHED {matched} / 11");
    if !diffs.is_empty() {
        std::process::exit(1);
    }
}
