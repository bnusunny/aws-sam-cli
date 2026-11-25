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
//! byte-identical file content after replacing embedded roots on the raw bytes, native binaries
//! included. The only volatile parts normalised are npm's debug-log timestamps and pip's temp-dir
//! names (plus, in an ELF file that embeds one, its build-id, and its hash in a wheel `RECORD`). The Python process's exit code is compared
//! with the one the Rust binary would exit with. Scratch is not compared (downloads, tarballs).
//! The dependencies dir is not pre-created.
//! Also normalised: Gradle's "BUILD FAILED in <time>". Zip/jar files are compared with their
//! timestamps zeroed (DOS times, timestamp extra fields), all other bytes as is; a case line says
//! when an archive was equal only that way. Java and .NET cases build both sides at the same path,
//! one after the other (see [`java_dotnet_cases`]). The work dir is canonicalised.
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
    /// testdata dir under upstream's tests/integration/workflows, or `local:<dir>` for a project
    /// under this crate's `parity-fixtures/` (scenarios upstream has no testdata for)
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
    /// `download_dependencies` of the first request
    download: bool,
    combine: bool,
    layer: bool,
    flags: Vec<&'static str>,
    options: Option<Value>,
    env: Vec<(&'static str, &'static str)>,
    /// prepare the testdata copy before building
    setup: Option<fn(&Path)>,
    /// `executable_search_paths`, relative to the testdata copy
    search_paths: Vec<String>,
    /// `mode` (`debug` / `release`)
    mode: Option<&'static str>,
    /// build both sides at the same path, one after the other (see [`run_case`])
    same_root: bool,
    /// the upstream testdata project this case counts towards (default: derived from the manifest)
    project: Option<String>,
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
            download: true,
            combine: true,
            layer: false,
            flags: vec![],
            options: None,
            env: vec![],
            setup: None,
            search_paths: vec![],
            mode: None,
            same_root: false,
            project: None,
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
    fn runtime(mut self, r: &'static str) -> Self {
        self.runtime = r;
        self
    }
    fn arch(mut self, a: &'static str) -> Self {
        self.architecture = a;
        self
    }
    fn no_download(mut self) -> Self {
        self.download = false;
        self
    }
    fn no_combine(mut self) -> Self {
        self.combine = false;
        self
    }
    fn options(mut self, o: Value) -> Self {
        self.options = Some(o);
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
        npm("npm-deps+no-download+deps-dir", "npm-deps")
            .no_download()
            .deps(Deps::Download),
        npm("npm-deps+no-download", "npm-deps").no_download(),
        npm("npm-deps+nodejs12.x", "npm-deps").runtime("nodejs12.x"),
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
    v.extend(extra_cases());
    v.extend(java_dotnet_cases());
    v
}

const JAVA_RUNTIMES: &[&str] = &["java8", "java11", "java17", "java21"];

/// `java_gradle`, `java_maven` and `dotnet_clipackage`: every upstream testdata project, with the
/// parameters upstream's integration tests build them with (`test_java_gradle.py`,
/// `test_java_maven.py`, `test_dotnet.py`). These run both sides at the same path, one after the
/// other: Gradle keys its build dir on the project's absolute path, and .NET embeds the source path
/// in the PE/PDB ids it derives (deterministic builds), so two different roots could never produce
/// equal bytes even when both tools behave identically.
fn java_dotnet_cases() -> Vec<Case> {
    let mut v = Vec::new();
    let case = |wf: &'static str,
                td: &'static str,
                lang,
                dm,
                rt,
                name: String,
                project: String,
                source: String,
                manifest: &str| {
        let mut c =
            Case::new(wf, &name, td, lang, dm, rt).src(&source, &format!("{source}/{manifest}"));
        c.same_root = true;
        c.project = Some(format!("{td}/{project}"));
        c
    };
    for &rt in JAVA_RUNTIMES {
        let gradle = |name: &str, kind: &str, project: &str, sub: &str| {
            let project = format!("{kind}/{rt}/{project}");
            let source = if sub.is_empty() {
                project.clone()
            } else {
                format!("{project}/{sub}")
            };
            case(
                "JavaGradleWorkflow",
                "java_gradle/testdata",
                "java",
                "gradle",
                rt,
                format!("gradle-{rt}-{name}"),
                project,
                source,
                "build.gradle",
            )
        };
        // the layer is published to mavenLocal and consumed (compileOnly) by with-layer-deps
        let mut layer = gradle("layer+layer", "single-build", "layer", "");
        layer.layer = true;
        let mut gradlew = gradle(
            "with-deps-gradlew+search-path",
            "single-build",
            "with-deps-gradlew",
            "",
        );
        gradlew.search_paths = vec![gradlew.source.clone()];
        // The wrappers pin Gradle 5.1.1 (java8) and 7.4 (java11/17), which cannot run on a newer
        // JDK than 11 / 17; give both tools the JDK the pinned Gradle supports.
        if let Some(home) = match rt {
            "java8" => Some("/usr/lib/jvm/java-11"),
            "java11" | "java17" => Some("/usr/lib/jvm/java-17"),
            _ => None,
        } {
            gradlew.env = vec![("JAVA_HOME", home)];
        }
        v.extend([
            gradle("with-deps", "single-build", "with-deps", ""),
            gradle("with-resources", "single-build", "with-resources", ""),
            gradle("with-test-deps", "single-build", "with-test-deps", ""),
            gradle("with-deps-broken", "single-build", "with-deps-broken", ""),
            gradle("with-deps+deps-dir", "single-build", "with-deps", "").deps(Deps::Download),
            gradle(
                "with-deps+deps-dir-no-combine",
                "single-build",
                "with-deps",
                "",
            )
            .deps(Deps::Download)
            .no_combine(),
            gradlew,
            layer,
            gradle("with-layer-deps", "single-build", "with-layer-deps", ""),
            gradle(
                "multi-with-deps-lambda1",
                "multi-build",
                "with-deps",
                "lambda1",
            ),
            gradle(
                "multi-with-deps-lambda2",
                "multi-build",
                "with-deps",
                "lambda2",
            ),
            gradle(
                "multi-inter-module-lambda1",
                "multi-build",
                "with-deps-inter-module",
                "lambda1",
            ),
            gradle(
                "multi-inter-module-lambda1+deps-dir",
                "multi-build",
                "with-deps-inter-module",
                "lambda1",
            )
            .deps(Deps::Download),
        ]);
        let maven = |name: &str, project: &str| {
            let project = format!("single-build/{rt}/{project}");
            case(
                "JavaMavenWorkflow",
                "java_maven/testdata",
                "java",
                "maven",
                rt,
                format!("maven-{rt}-{name}"),
                project.clone(),
                project,
                "pom.xml",
            )
        };
        let mut mlayer = maven("layer+layer", "layer");
        mlayer.layer = true;
        v.extend([
            maven("no-deps", "no-deps"),
            maven("with-deps", "with-deps"),
            maven("with-deps-broken", "with-deps-broken"),
            maven("with-deps+deps-dir", "with-deps").deps(Deps::Download),
            maven("with-deps+deps-dir-no-combine", "with-deps")
                .deps(Deps::Download)
                .no_combine(),
            mlayer,
            maven("with-layer-deps", "with-layer-deps"),
        ]);
    }
    let dotnet = |name: String, project: String, rt: &'static str| {
        case(
            "DotnetCliPackageBuilder",
            "dotnet_clipackage/testdata",
            "dotnet",
            "cli-package",
            rt,
            name,
            project.clone(),
            project,
            "aws-lambda-tools-defaults.json",
        )
    };
    for (n, rt) in [("6", "dotnet6"), ("8", "dotnet8"), ("10", "dotnet10")] {
        v.push(dotnet(
            format!("dotnet-WithDefaultsFile{n}"),
            format!("WithDefaultsFile{n}"),
            rt,
        ));
        v.push(
            dotnet(
                format!("dotnet-WithDefaultsFile{n}+arm64"),
                format!("WithDefaultsFile{n}"),
                rt,
            )
            .arch("arm64"),
        );
        v.push(dotnet(
            format!("dotnet-CustomRuntime{n}"),
            format!("CustomRuntime{n}"),
            rt,
        ));
    }
    let mut debug = dotnet(
        "dotnet-WithDefaultsFile8+mode-debug".into(),
        "WithDefaultsFile8".into(),
        "dotnet8",
    );
    debug.mode = Some("debug");
    v.push(debug);
    v.push(
        dotnet(
            "dotnet-WithDefaultsFile8+options".into(),
            "WithDefaultsFile8".into(),
            "dotnet8",
        )
        .options(json!({"--framework": "net8.0", "ignored-option": "x"})),
    );
    v
}

/// The independent review's probe scenarios (`parity-fixtures/`), plus the upstream integration
/// tests (`test_python_pip.py`) that have no testdata of their own.
fn extra_cases() -> Vec<Case> {
    let pip = |name: &str, dir: &'static str, req: &str| {
        Case::new("PythonPipBuilder", name, dir, "python", "pip", PIP_RT).src("", req)
    };
    let upstream_pip = |name: &str, req: &str| pip(name, "python_pip/testdata", req);
    let npm = |name: &str, dir: &'static str, source: &str| {
        let manifest = if source.is_empty() {
            "package.json".to_string()
        } else {
            format!("{source}/package.json")
        };
        Case::new("NodejsNpmBuilder", name, dir, "nodejs", "npm", NODE_RT).src(source, &manifest)
    };
    let peer = |name: &str| npm(name, "local:npm-peer", "");
    let ws = |name: &str| npm(name, "local:npm-ws", "packages/fn");
    vec![
        pip("py-native", "local:py-native", "requirements.txt"),
        pip("py-native+arm64", "local:py-native", "requirements.txt").arch("arm64"),
        pip("py-native+python3.9", "local:py-native", "requirements.txt").runtime("python3.9"),
        pip("py-markers", "local:py-markers", "requirements.txt"),
        pip("py-unknown-package", "local:py-unknown", "requirements.txt"),
        upstream_pip("numpy+no-download", "requirements-numpy.txt").no_download(),
        upstream_pip("numpy+no-download+deps-dir", "requirements-numpy.txt")
            .no_download()
            .deps(Deps::Download),
        // test_mismatch_runtime_python_project
        upstream_pip("numpy+python3.11", "requirements-numpy.txt").runtime("python3.11"),
        // test_runtime_validate_python_project_fail_open_unsupported_runtime
        upstream_pip("numpy+python3.99", "requirements-numpy.txt").runtime("python3.99"),
        // test_build_succeeds_with_mismatched_runtime_when_no_requirements
        upstream_pip("no-manifest+python3.11", "requirements-missing.txt").runtime("python3.11"),
        upstream_pip("numpy+sparc", "requirements-numpy.txt").arch("sparc"),
        // experimentalBuildPerformance across the matrix (upstream `parameterized_class`)
        upstream_pip("numpy+build-performance", "requirements-numpy.txt")
            .flags(&["experimentalBuildPerformance"]),
        upstream_pip("wrapt-sdist+build-performance", "requirements-wrapt.txt")
            .flags(&["experimentalBuildPerformance"]),
        upstream_pip("numpy-deps-dir+build-performance", "requirements-numpy.txt")
            .deps(Deps::Download)
            .flags(&["experimentalBuildPerformance"]),
        peer("npm-peer-optional-dev"),
        peer("npm-peer-optional-dev+use_npm_ci").options(json!({"use_npm_ci": true})),
        peer("npm-peer-optional-dev+no-download+deps-dir")
            .no_download()
            .deps(Deps::Download),
        peer("npm-peer-optional-dev+deps-dir-no-combine")
            .deps(Deps::Download)
            .no_combine(),
        peer("npm-peer-optional-dev+deps-dir-reuse").deps(Deps::Reuse),
        ws("npm-workspaces"),
        ws("npm-workspaces+monorepo-flag").flags(&["experimentalNodejsMonorepo"]),
        ws("npm-workspaces+in-source").in_source(),
        ws("npm-workspaces+in-source+monorepo-flag")
            .in_source()
            .flags(&["experimentalNodejsMonorepo"]),
    ]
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
    if !case.search_paths.is_empty() {
        params["executable_search_paths"] = json!(case
            .search_paths
            .iter()
            .map(|p| s(td.join(p)))
            .collect::<Vec<_>>());
    }
    if let Some(m) = case.mode {
        params["mode"] = json!(m);
    }
    json!({"jsonschema": "2.0", "id": 1, "method": "LambdaBuilder.build", "params": params})
        .to_string()
}

/// (process exit code, error code or 0, message)
type Outcome = (i32, i64, String);

/// pip's random temp dirs (`tempfile.mkdtemp(prefix="pip-<kind>-")`, 8 random characters) and
/// the `<name>_<uuid4 hex>` checkout dirs pip makes inside them.
const PIP_TMP: &str = r"pip-[a-z]+(?:-[a-z]+)*-[a-z0-9_]{8}(?:/[A-Za-z0-9_.-]+_[0-9a-f]{32})?";

/// The only volatile parts tolerated: npm's timestamped debug-log path and pip temp-dir names.
fn normalise_message(m: &str) -> String {
    let re = regex::Regex::new(r"_logs/[0-9T_:.Z-]+-debug-[0-9]+\.log").expect("regex");
    let m = re.replace_all(m, "_logs/<TS>-debug.log");
    let pip = regex::Regex::new(PIP_TMP).expect("regex");
    let m = pip.replace_all(&m, "<PIP-TMP>");
    // Gradle's wall-clock build time ("BUILD FAILED in 1m 2s", "... in 624ms").
    let took = regex::Regex::new(r"BUILD (FAILED|SUCCESSFUL) in (?:\d+h )?(?:\d+m )?\d+m?s")
        .expect("regex");
    took.replace_all(&m, "BUILD $1 in <T>").into_owned()
}

fn has_pip_tmp(bytes: &[u8]) -> bool {
    regex::bytes::Regex::new(PIP_TMP)
        .expect("regex")
        .is_match(bytes)
}

/// File content with roots and pip temp-dir names replaced. A C extension built from an sdist
/// embeds pip's random build dir in its DWARF, whose string order, offsets and build-id hash all
/// follow from that name: for an ELF file that contains one, the `.debug*` sections and the
/// build-id note are zeroed. Code, data and symbol tables are still compared byte for byte.
fn normalise_content(bytes: &[u8], root: &[u8]) -> Vec<u8> {
    if !has_pip_tmp(bytes) {
        return replace_bytes(bytes, root, b"<ROOT>");
    }
    // Mask first: the section table's offsets hold only before any replacement changes lengths.
    let mut b = bytes.to_vec();
    mask_elf_build_dir_sections(&mut b);
    let b = replace_bytes(&b, root, b"<ROOT>");
    regex::bytes::Regex::new(PIP_TMP)
        .expect("regex")
        .replace_all(&b, &b"<PIP-TMP>"[..])
        .into_owned()
}

/// Zero `.debug*` and `.note.gnu.build-id` in a 64-bit little-endian ELF (Linux x86_64/arm64).
fn mask_elf_build_dir_sections(b: &mut [u8]) {
    if !b.starts_with(b"\x7fELF") || b.get(4) != Some(&2) || b.get(5) != Some(&1) {
        return;
    }
    let u16_at = |b: &[u8], o: usize| {
        b.get(o..o + 2)
            .map(|s| u16::from_le_bytes([s[0], s[1]]) as usize)
    };
    let u32_at = |b: &[u8], o: usize| {
        b.get(o..o + 4)
            .map(|s| u32::from_le_bytes(s.try_into().expect("4 bytes")) as usize)
    };
    let u64_at = |b: &[u8], o: usize| {
        b.get(o..o + 8)
            .map(|s| u64::from_le_bytes(s.try_into().expect("8 bytes")) as usize)
    };
    let (Some(shoff), Some(shentsize), Some(shnum), Some(shstrndx)) = (
        u64_at(b, 0x28),
        u16_at(b, 0x3A),
        u16_at(b, 0x3C),
        u16_at(b, 0x3E),
    ) else {
        return;
    };
    let header = |i: usize| shoff + i * shentsize;
    let Some(strtab) = u64_at(b, header(shstrndx) + 0x18) else {
        return;
    };
    let mut ranges = Vec::new();
    for i in 0..shnum {
        let h = header(i);
        let (Some(name), Some(kind), Some(off), Some(size)) = (
            u32_at(b, h),
            u32_at(b, h + 4),
            u64_at(b, h + 0x18),
            u64_at(b, h + 0x20),
        ) else {
            return;
        };
        let name_bytes = b.get(strtab + name..).unwrap_or_default();
        let name_end = name_bytes.iter().position(|c| *c == 0).unwrap_or(0);
        let name = &name_bytes[..name_end];
        const SHT_NOBITS: usize = 8;
        if kind != SHT_NOBITS && (name.starts_with(b".debug") || name == b".note.gnu.build-id") {
            ranges.push(off..(off + size).min(b.len()));
        }
    }
    for r in ranges {
        if let Some(s) = b.get_mut(r) {
            s.fill(0);
        }
    }
}

/// A wheel `RECORD` hashes each installed file; for a file whose content held a pip temp-dir
/// name (see [`normalise_content`]) that hash is masked, as it only reflects the dir name.
fn normalise_record(record: &[u8], site: &Path) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(record) else {
        return record.to_vec();
    };
    text.split_inclusive('\n')
        .map(|line| {
            let mut f: Vec<&str> = line.splitn(3, ',').collect();
            if f.len() == 3
                && fs::read(site.join(f[0]))
                    .map(|b| has_pip_tmp(&b))
                    .unwrap_or(false)
            {
                f[1] = "<pip-tmp-hash>";
            }
            f.join(",")
        })
        .collect::<String>()
        .into_bytes()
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
    /// raw link text, root replaced
    Link(String),
    /// a zip/jar: hash with every zip timestamp zeroed, permission bits, raw-bytes hash
    Archive(u64, u32, u64),
}

/// Equal entries; archives compare with their timestamps masked.
fn same(a: &Entry, b: &Entry) -> bool {
    match (a, b) {
        (Entry::Archive(m1, p1, _), Entry::Archive(m2, p2, _)) => m1 == m2 && p1 == p2,
        _ => a == b,
    }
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
            let mut bytes = fs::read(&p).unwrap_or_default();
            if name == "RECORD" && dir.extension().is_some_and(|e| e == "dist-info") {
                bytes = normalise_record(&bytes, dir.parent().unwrap_or(dir));
            }
            let hash = |b: &[u8]| {
                let mut h = DefaultHasher::new();
                h.write(&normalise_content(b, &root_b));
                h.finish()
            };
            let mut masked = bytes.clone();
            let is_archive = [".jar", ".zip", ".nupkg"].iter().any(|e| name.ends_with(e))
                && lambda_builders::zipinfo::mask_timestamps(&mut masked);
            out.insert(
                rel,
                if is_archive {
                    Entry::Archive(hash(&masked), mode(&meta), hash(&bytes))
                } else {
                    Entry::File(hash(&bytes), mode(&meta))
                },
            );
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
    let src = match case.testdata.strip_prefix("local:") {
        Some(dir) => Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("parity-fixtures")
            .join(dir),
        None => upstream
            .join("tests/integration/workflows")
            .join(case.testdata),
    };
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
    let first = outcome(run(&request(case, side, case.download)), &side.root);
    if case.deps != Deps::Reuse || first.1 != 0 {
        return first;
    }
    let _ = fs::remove_dir_all(side.artifacts());
    fs::create_dir_all(side.artifacts()).expect("mkdir");
    outcome(run(&request(case, side, false)), &side.root)
}

type Snapshot = BTreeMap<String, Entry>;

/// Build one case with both tools. Normally each side has its own root (`py/`, `rs/`). With
/// `same_root` both build at `side/`, Python first; each tree is snapshotted right after its build
/// and then moved to `py/` or `rs/` for inspection.
fn run_case(
    case: &Case,
    dir: &Path,
    upstream: &Path,
    py: &Path,
) -> (Outcome, Outcome, Snapshot, Snapshot) {
    let python = |r: &str| run_python(py, r, &case.env);
    let rust = |r: &str| run_rust(r, &case.env);
    if !case.same_root {
        let (pys, rss) = (
            Side {
                root: dir.join("py"),
            },
            Side {
                root: dir.join("rs"),
            },
        );
        prepare(&pys, case, upstream);
        prepare(&rss, case, upstream);
        let po = build(&pys, case, &python);
        let ro = build(&rss, case, &rust);
        return (po, ro, snapshots(&pys), snapshots(&rss));
    }
    let _ = fs::remove_dir_all(dir);
    let side = Side {
        root: dir.join("side"),
    };
    let one = |label: &str, run: &dyn Fn(&str) -> (String, i32)| {
        prepare(&side, case, upstream);
        let o = build(&side, case, run);
        let snap = snapshots(&side);
        fs::rename(&side.root, dir.join(label)).expect("move side");
        (o, snap)
    };
    let (po, ps) = one("py", &python);
    let (ro, rs) = one("rs", &rust);
    (po, ro, ps, rs)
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
    // A symlinked work dir (e.g. `/home/x -> /local/home/x`) makes upstream's gradle workflow look
    // for its build dir under the unresolved path while Gradle writes it under the resolved one, so
    // both tools would equally produce nothing. Build under the resolved path.
    let work = fs::canonicalize(&work).expect("resolve work dir");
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
        let (po, ro, ps, rs) = run_case(&case, &dir, &upstream, &py);
        let mut problems = Vec::new();
        if po != ro {
            problems.push(format!("outcome: python={po:?} rust={ro:?}"));
        }
        let keys: BTreeSet<&String> = ps.keys().chain(rs.keys()).collect();
        let mut masked_only = 0;
        for k in keys {
            match (ps.get(k), rs.get(k)) {
                (Some(a), Some(b)) if same(a, b) => {
                    if a != b {
                        masked_only += 1;
                    }
                }
                (a, b) => problems.push(format!("{k}: python={a:?} rust={b:?}")),
            }
        }
        let ok = problems.is_empty();
        let status = if ok { "MATCH" } else { "DIFF " };
        let files = ps.keys().filter(|k| k.starts_with("artifacts/")).count();
        let mut result = if po.1 == 0 {
            "built".to_string()
        } else {
            format!("error {}", po.1)
        };
        if masked_only > 0 {
            result += &format!(", {masked_only} archives equal only with timestamps masked");
        }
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
        let project = case.manifest.split('/').next().unwrap_or("");
        let pk = (
            case.workflow,
            if let Some(p) = &case.project {
                p.clone()
            } else if case.workflow == "PythonPipBuilder" {
                format!("{}/{}", case.testdata, case.manifest)
            } else {
                format!("{}/{project}", case.testdata)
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
