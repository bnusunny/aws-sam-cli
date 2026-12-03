//! M3 parity harness: build upstream's integration-test projects with the Python reference
//! (aws-lambda-builders 1.71.0's JSON-RPC entry point from the `--upstream` checkout through
//! `tests/oracle/lambda_builders_oracle.py`, the entry point `sam build --use-container` uses;
//! `--python-builder` replaces it, unchecked) and with this crate (the same JSON request through
//! [`lambda_builders::rpc::handle_request`], in process), then compare the resulting trees.
//!
//! ```text
//! cargo run -p lambda-builders --bin lambda-builders-parity -- \
//!     --upstream <aws-lambda-builders checkout> [--python-builder <path>] [--only <case-substring>] [--keep] [--py-vs-py] [--exact (--only is a comma list of case names)]
//!     (env `PARITY_UNMASK=<name>,..|all` turns normalisations off; see `mask`)
//! ```
//!
//! `make parity-builders` runs it with the pinned toolchains on `PATH` and `DOTNET_ROOT`
//! (the dotnet 8 + 10 root defaults to `~/.local/opt/dotnet-multi`; see the Makefile).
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
//! one after the other (see [`java_dotnet_cases`]). The work dir is canonicalised. Gradle runs on
//! both sides with this run's own `GRADLE_USER_HOME` (see [`GradleHome`]).
//! A workflow MATCHES when all of its cases match.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::hash::{DefaultHasher, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

use lambda_builders::utils::{copytree, listdir_os, which};

#[path = "parity/builders_c.rs"]
mod builders_c;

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
    fn mode(mut self, m: &'static str) -> Self {
        self.mode = Some(m);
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
    v.extend(builders_a_cases());
    v.extend(java_dotnet_cases());
    v.extend(builders_c::cases());
    v.extend(missing_tool_cases());
    v
}

/// Review r4: each r4 workflow with its tool missing (`PATH` holds no tools; the Python reference
/// is started by absolute path, its interpreter by its absolute shebang). Both sides must fail
/// with the same error code and text; these are expected errors.
fn missing_tool_cases() -> Vec<Case> {
    const NO_TOOLS: (&str, &str) = ("PATH", "/nonexistent-review-r4-bin");
    let c = |wf, name: &str, td, lang, dm, rt, src: &str, manifest: &str| {
        let mut c = Case::new(wf, name, td, lang, dm, rt).src(src, manifest);
        c.env = vec![NO_TOOLS];
        c
    };
    let gradle = "single-build/java21/with-deps";
    let maven = "single-build/java21/no-deps";
    vec![
        c(
            "RubyBundlerBuilder",
            "missing-tool",
            "ruby_bundler/testdata",
            "ruby",
            "bundler",
            RUBY_RT,
            "no-deps",
            "no-deps/Gemfile",
        ),
        c(
            "NodejsNpmEsbuildBuilder",
            "missing-tool",
            "nodejs_npm_esbuild/testdata",
            "nodejs",
            "npm-esbuild",
            NODE_RT,
            "no-deps-esbuild",
            "no-deps-esbuild/package.json",
        )
        .options(json!({"entry_points": ["included.js"]})),
        c(
            "PythonUvBuilder",
            "missing-tool",
            "python_uv/testdata",
            "python",
            "uv",
            PIP_RT,
            "",
            "requirements-simple.txt",
        ),
        c(
            "JavaGradleWorkflow",
            "missing-tool",
            "java_gradle/testdata",
            "java",
            "gradle",
            "java21",
            gradle,
            &format!("{gradle}/build.gradle"),
        ),
        c(
            "JavaMavenWorkflow",
            "missing-tool",
            "java_maven/testdata",
            "java",
            "maven",
            "java21",
            maven,
            &format!("{maven}/pom.xml"),
        ),
        c(
            "DotnetCliPackageBuilder",
            "missing-tool",
            "dotnet_clipackage/testdata",
            "dotnet",
            "cli-package",
            "dotnet8",
            "WithDefaultsFile8",
            "WithDefaultsFile8/aws-lambda-tools-defaults.json",
        ),
        c(
            "GoModulesBuilder",
            "missing-tool",
            "go_modules/testdata",
            "go",
            "modules",
            "go1.x",
            "no-deps",
            "no-deps/go.mod",
        )
        .options(json!({"artifact_executable_name": "no-deps-main"})),
        c(
            "RustCargoLambdaBuilder",
            "missing-tool",
            "rust_cargo/testdata",
            "rust",
            "cargo",
            "provided",
            "hello",
            "hello/Cargo.toml",
        ),
        c(
            "CustomMakeBuilder",
            "missing-tool",
            "custom_make/testdata",
            "provided",
            "",
            "provided",
            "makefile-root",
            "makefile-root/Makefile",
        )
        .options(json!({"build_logical_id": "HelloWorldFunction"})),
    ]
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

const RUBY_RT: &str = "ruby3.2";

fn npm_install(dir: &Path, args: &[&str]) {
    let st = Command::new("npm")
        .args(["install", "--silent", "--no-audit", "--no-fund"])
        .args(args)
        .current_dir(dir)
        .status()
        .expect("npm install");
    assert!(st.success(), "npm install in {} failed", dir.display());
}

/// `NodejsNpmWorkflow.prepare_shared_project` at the monorepo root: `npm install --install-links`.
fn esbuild_shared_install(root: &Path) {
    npm_install(&root.join("workspaces-monorepo"), &["--install-links"]);
}

/// A source dir holding `pyproject-numpy.toml` as its `pyproject.toml`.
fn uv_numpy_project(root: &Path) {
    let d = root.join("numpy-project");
    fs::create_dir_all(&d).expect("mkdir");
    for f in ["main.py", "__init__.py"] {
        fs::copy(root.join(f), d.join(f)).expect("copy");
    }
    fs::copy(root.join("pyproject-numpy.toml"), d.join("pyproject.toml")).expect("copy");
}

fn uv_drop_workspace_lock(root: &Path) {
    fs::remove_file(root.join("workspace/uv.lock")).expect("rm uv.lock");
}

/// A locked uv project beside requirements files that would fail the build if chosen.
fn uv_detect_project(root: &Path) {
    let d = root.join("detect");
    fs::create_dir_all(&d).expect("mkdir");
    for f in ["pyproject.toml", "uv.lock"] {
        fs::copy(root.join(f), d.join(f)).expect("copy");
    }
    for f in ["requirements.txt", "requirements-dev.txt"] {
        fs::write(
            d.join(f),
            "this-package-does-not-exist-lambda-builders==1.0\n",
        )
        .expect("write");
    }
}

fn uv_require_hashes_project(root: &Path) {
    let d = root.join("hashes");
    fs::create_dir_all(&d).expect("mkdir");
    fs::copy(root.join("uv.lock"), d.join("uv.lock")).expect("copy");
    let text = fs::read_to_string(root.join("pyproject.toml")).expect("read");
    fs::write(
        d.join("pyproject.toml"),
        text + "\n[tool.uv.pip]\nrequire-hashes = true\n",
    )
    .expect("write");
}

fn esbuild_binary_install(root: &Path) {
    npm_install(&root.join("esbuild-binary"), &[]);
}

/// python_uv, nodejs_npm_esbuild and ruby_bundler: upstream's integration testdata projects,
/// with the variants of their integration tests.
fn builders_a_cases() -> Vec<Case> {
    let ruby = |name: &str, project: &str| {
        Case::new(
            "RubyBundlerBuilder",
            name,
            "ruby_bundler/testdata",
            "ruby",
            "bundler",
            RUBY_RT,
        )
        .src(project, &format!("{project}/Gemfile"))
    };
    let mut v = vec![];
    for p in ["no-deps", "with-deps", "excluded-files", "broken-deps"] {
        v.push(ruby(p, p));
    }
    let esb = |name: &str, project: &str, entry_points: &[&str]| {
        Case::new(
            "NodejsNpmEsbuildBuilder",
            name,
            "nodejs_npm_esbuild/testdata",
            "nodejs",
            "npm-esbuild",
            NODE_RT,
        )
        .src(project, &format!("{project}/package.json"))
        .options(json!({ "entry_points": entry_points }))
    };
    let opts = |c: Case, extra: Value| {
        let mut o = c.options.clone().unwrap_or(json!({}));
        for (k, val) in extra.as_object().expect("object") {
            o[k] = val.clone();
        }
        c.options(o)
    };
    let outside = |name: &str| {
        esb(name, "x", &["included.ts"]).src(
            "esbuild-manifest-outside-root/src",
            "esbuild-manifest-outside-root/manifest/package.json",
        )
    };
    let uv = |name: &str, manifest: &str, runtime: &'static str| {
        Case::new(
            "PythonUvBuilder",
            name,
            "python_uv/testdata",
            "python",
            "uv",
            runtime,
        )
        .src("", manifest)
    };
    let uv_local = |name: &str, dir: &'static str, manifest: &str| {
        Case::new("PythonUvBuilder", name, dir, "python", "uv", PIP_RT).src("", manifest)
    };
    let with_setup = |mut c: Case, f: fn(&Path)| {
        c.setup = Some(f);
        c
    };
    v.extend([
        // test_workflow_uses_requirements_txt_file / _with_dependencies_dir
        uv(
            "requirements-simple",
            "requirements-simple.txt",
            "python3.9",
        ),
        uv(
            "requirements-simple+deps-dir",
            "requirements-simple.txt",
            "python3.9",
        )
        .deps(Deps::Download),
        uv(
            "requirements-simple+deps-dir-reuse",
            "requirements-simple.txt",
            "python3.9",
        )
        .deps(Deps::Reuse),
        uv(
            "requirements-simple+deps-dir-no-combine",
            "requirements-simple.txt",
            "python3.9",
        )
        .deps(Deps::Download)
        .no_combine(),
        uv(
            "requirements-simple+no-download+deps-dir",
            "requirements-simple.txt",
            "python3.9",
        )
        .no_download()
        .deps(Deps::Download),
        // test_workflow_uses_pyproject_toml_file / _with_lock_file: testdata's own uv.lock
        uv("pyproject+uv.lock", "pyproject.toml", "python3.9"),
        uv("pyproject+uv.lock+deps-dir", "pyproject.toml", "python3.12").deps(Deps::Download),
        uv("numpy+python3.13", "requirements-numpy.txt", "python3.13"),
        uv(
            "numpy+python3.12+arm64",
            "requirements-numpy.txt",
            "python3.12",
        )
        .arch("arm64"),
        uv("numpy+python3.12", "requirements-numpy.txt", "python3.12"),
        uv("wrapt+python3.13", "requirements-wrapt.txt", "python3.13"),
        uv(
            "invalid+python3.13",
            "requirements-invalid.txt",
            "python3.13",
        ),
        uv("inflate", "requirements-inflate.txt", "python3.12"),
        uv("simple+python3.99", "requirements-simple.txt", "python3.99"),
        // uv.lock is not a manifest
        uv("uv.lock-as-manifest", "uv.lock", "python3.12"),
        // test_workflow_builds_numpy_with_pyproject: no lock, so `uv lock` writes one in source
        with_setup(
            uv(
                "pyproject-numpy+python3.13",
                "numpy-project/pyproject.toml",
                "python3.13",
            ),
            uv_numpy_project,
        )
        .src("numpy-project", "numpy-project/pyproject.toml"),
        // test_workflow_reuses_existing_workspace_lock / _builds_with_dependencies_within_workspace
        uv("workspace", "workspace/app/pyproject.toml", "python3.12")
            .src("workspace/app", "workspace/app/pyproject.toml"),
        with_setup(
            uv(
                "workspace+no-lock",
                "workspace/app/pyproject.toml",
                "python3.12",
            )
            .src("workspace/app", "workspace/app/pyproject.toml"),
            uv_drop_workspace_lock,
        ),
        // test_workflow_detects_uv_project_over_requirements_files
        with_setup(
            uv(
                "detect-uv-project",
                "detect/no-manifest-given",
                "python3.12",
            )
            .src("detect", "detect/no-manifest-given"),
            uv_detect_project,
        ),
        // test_workflow_uses_lock_file_with_require_hashes
        with_setup(
            uv("require-hashes", "hashes/pyproject.toml", "python3.12")
                .src("hashes", "hashes/pyproject.toml"),
            uv_require_hashes_project,
        ),
        uv_local("opts+groups+extras", "local:uv-opts", "pyproject.toml")
            .options(json!({"uv_groups": ["lambda"], "uv_extras": ["dns"]})),
        uv_local("opts+all-extras", "local:uv-opts", "pyproject.toml")
            .options(json!({"uv_all_extras": true})),
        uv_local("opts+bad-option", "local:uv-opts", "pyproject.toml")
            .options(json!({"uv_groups": "lambda"})),
        uv_local("prune+boto3", "local:uv-prune", "pyproject.toml")
            .options(json!({"uv_prune": ["boto3"]})),
        uv_local("prune+not-locked", "local:uv-prune", "pyproject.toml")
            .options(json!({"uv_prune": ["not-a-locked-package"]})),
        uv_local("prune+project-itself", "local:uv-prune", "pyproject.toml")
            .options(json!({"uv_prune": ["PruneApp"]})),
        uv_local("prune+on-requirements", "local:uv-six", "requirements.txt")
            .options(json!({"uv_prune": ["six"]})),
        {
            let mut c = uv_local(
                "six+UV_COMPILE_BYTECODE",
                "local:uv-six",
                "requirements.txt",
            );
            c.env = vec![("UV_COMPILE_BYTECODE", "1")];
            c
        },
        {
            let mut c = uv_local(
                "six+UV_COMPILE_BYTECODE+option-false",
                "local:uv-six",
                "requirements.txt",
            )
            .options(json!({"uv_compile_bytecode": false}));
            c.env = vec![("UV_COMPILE_BYTECODE", "1")];
            c
        },
        uv_local("six+compile-bytecode", "local:uv-six", "requirements.txt")
            .options(json!({"uv_compile_bytecode": true})),
        uv_local("warnings", "local:uv-warn", "pyproject.toml"),
        uv_local("no-manifest", "local:uv-none", "requirements.txt"),
    ]);
    v.extend([
        esb("with-deps-esbuild", "with-deps-esbuild", &["included.js"]),
        esb(
            "with-deps-esbuild-multiple-entrypoints",
            "with-deps-esbuild-multiple-entrypoints",
            &["included.js", "included2.js"],
        ),
        esb(
            "with-deps-esbuild-typescript",
            "with-deps-esbuild-typescript",
            &["included.ts"],
        ),
        esb("no-deps-esbuild", "no-deps-esbuild", &["included.js"]),
        // test_no_options_passed_to_esbuild
        {
            let mut c = esb("with-deps-esbuild+no-options", "with-deps-esbuild", &[]);
            c.options = None;
            c
        },
        esb(
            "implicit-file-types",
            "implicit-file-types",
            &["included", "implicit"],
        ),
        esb("no-package-esbuild", "no-package-esbuild", &["included"]),
        esb(
            "with-deps-no-node_modules+no-download+deps-dir",
            "with-deps-no-node_modules",
            &["included.js"],
        )
        .no_download()
        .deps(Deps::Download),
        esb(
            "with-deps-no-node_modules+deps-dir",
            "with-deps-no-node_modules",
            &["included.js"],
        )
        .deps(Deps::Download),
        esb(
            "with-deps-no-node_modules+deps-dir-reuse",
            "with-deps-no-node_modules",
            &["included.js"],
        )
        .deps(Deps::Reuse),
        esb(
            "with-deps-no-node_modules+no-download",
            "with-deps-no-node_modules",
            &["included.js"],
        )
        .no_download(),
        esb(
            "with-deps-no-node_modules+deps-dir-no-combine",
            "with-deps-no-node_modules",
            &["included.js"],
        )
        .deps(Deps::Download)
        .no_combine(),
        opts(
            esb(
                "with-deps-esbuild-externals",
                "with-deps-esbuild-externals",
                &["included.js"],
            ),
            json!({"external": ["minimal-request-promise"]}),
        ),
        opts(
            esb(
                "with-deps-esbuild+external-node_modules",
                "with-deps-esbuild",
                &["included.js"],
            ),
            json!({"external": ["./node_modules/*"]}),
        ),
        opts(
            esb(
                "no-deps-esbuild-loader",
                "no-deps-esbuild-loader",
                &["included.js"],
            ),
            json!({"loader": [".reference=json"]}),
        ),
        opts(
            esb(
                "with-deps-esbuild+sourcemap",
                "with-deps-esbuild",
                &["included.js"],
            ),
            json!({"sourcemap": true}),
        ),
        opts(
            esb(
                "with-deps-esbuild+mjs",
                "with-deps-esbuild",
                &["included.js"],
            ),
            json!({"sourcemap": true, "out_extension": [".js=.mjs"]}),
        ),
        opts(
            esb(
                "with-deps-esbuild+no-sources-content",
                "with-deps-esbuild",
                &["included.js"],
            ),
            json!({"sourcemap": true, "sources_content": "false"}),
        ),
        opts(
            esb(
                "with-deps-esbuild+use_npm_ci",
                "with-deps-esbuild",
                &["included.js"],
            ),
            json!({"use_npm_ci": true}),
        ),
        opts(
            esb(
                "with-deps-esbuild+bad-option",
                "with-deps-esbuild",
                &["included.js"],
            ),
            json!({"minify": 1}),
        ),
        esb(
            "with-deps-esbuild+in-source",
            "with-deps-esbuild",
            &["included.js"],
        )
        .in_source(),
        esb(
            "with-local-dependency+in-source",
            "with-local-dependency",
            &["included.js"],
        )
        .in_source(),
        esb(
            "workspaces-monorepo+in-source+monorepo-flag",
            "x",
            &["included.js"],
        )
        .src(
            "workspaces-monorepo/packages/fn",
            "workspaces-monorepo/packages/fn/package.json",
        )
        .in_source()
        .flags(&["experimentalNodejsMonorepo"]),
        // test_shared_install_then_bundles_a_workspace_member_without_downloading
        {
            let mut c = esb(
                "workspaces-monorepo+shared-install+in-source+no-download",
                "x",
                &["included.js"],
            )
            .src(
                "workspaces-monorepo/packages/fn",
                "workspaces-monorepo/packages/fn/package.json",
            )
            .in_source()
            .no_download()
            .flags(&["experimentalNodejsMonorepo"]);
            c.setup = Some(esbuild_shared_install);
            c
        },
        outside("esbuild-manifest-outside-root"),
        outside("esbuild-manifest-outside-root+deps-dir-no-combine")
            .deps(Deps::Download)
            .no_combine(),
        outside("esbuild-manifest-outside-root+deps-dir").deps(Deps::Download),
        esb(
            "esbuild-manifest-outside-root-with-local-depends+in-source",
            "x",
            &["included.ts"],
        )
        .src(
            "esbuild-manifest-outside-root-with-local-depends/src",
            "esbuild-manifest-outside-root-with-local-depends/manifest/package.json",
        )
        .in_source(),
        // test_builds_with_external_esbuild: esbuild 0.14 from the esbuild-binary project
        {
            let mut c = esb(
                "no-deps-esbuild+esbuild-binary",
                "no-deps-esbuild",
                &["included.js"],
            );
            c.search_paths = vec!["esbuild-binary/node_modules/.bin".into()];
            c.setup = Some(esbuild_binary_install);
            c
        },
        {
            let mut c = esb(
                "with-deps-no-node_modules+esbuild-binary+deps-dir-no-combine",
                "with-deps-no-node_modules",
                &["included.js"],
            )
            .deps(Deps::Download)
            .no_combine();
            c.search_paths = vec!["esbuild-binary/node_modules/.bin".into()];
            c.setup = Some(esbuild_binary_install);
            c
        },
        // test_must_log_warning_if_gemfile_not_found: a manifest path that does not exist
        ruby("excludes-gemfile", "excludes-gemfile")
            .src("excludes-gemfile", "excludes-gemfile/non/existent/manifest"),
        ruby("with-deps+no-download+deps-dir", "with-deps")
            .no_download()
            .deps(Deps::Download),
        ruby("with-deps+deps-dir", "with-deps").deps(Deps::Download),
        ruby("with-deps+no-download", "with-deps").no_download(),
        ruby("with-deps+deps-dir-reuse", "with-deps").deps(Deps::Reuse),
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
    // `<TESTDATA>` in an option string is this side's testdata copy.
    let mut options = case.options.clone().unwrap_or(json!({}));
    if let Some(o) = options.as_object_mut() {
        for v in o.values_mut() {
            if let Some(t) = v.as_str().filter(|t| t.contains("<TESTDATA>")) {
                *v = json!(t.replace("<TESTDATA>", &s(td.clone())));
            }
        }
    }
    // "" is no dependency manager (`provided`), sent as null like SAM CLI does.
    let dm = Some(case.dependency_manager).filter(|d| !d.is_empty());
    let mut params = json!({
        "__protocol_version": "0.3",
        "capability": {"language": case.language, "dependency_manager": dm, "application_framework": null},
        "source_dir": s(if case.source.is_empty() { td.clone() } else { td.join(&case.source) }),
        "artifacts_dir": s(side.artifacts()),
        "scratch_dir": s(side.scratch()),
        "manifest_path": s(td.join(&case.manifest)),
        "runtime": case.runtime,
        "optimizations": {},
        "options": options,
        "architecture": case.architecture,
        "is_building_layer": case.layer,
        "experimental_flags": case.flags,
        "download_dependencies": download,
        "combine_dependencies": case.combine,
    });
    if let Some(b) = case.build_in_source {
        params["build_in_source"] = json!(b);
    }
    if let Some(m) = case.mode {
        params["mode"] = json!(m);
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

/// A native gem's build logs (`gem_make.out`, `mkmf.log`, installed under `vendor/bundle`) name
/// rubygems' `Dir.mktmpdir(".gem.")` install dir (`.gem.<date>-<pid>-<random>`) and gcc's random
/// temp objects (`cc<6 random>.o`, `.ltrans<n>.ltrans.o` under LTO). Both are random per run, Python vs Python.
const GEM_BUILD_TMP: &str =
    r"\.gem\.[0-9]{8}-[0-9]+-[a-z0-9]+|/cc[A-Za-z0-9]{6}\.(?:ltrans[0-9]+\.(?:ltrans\.)?)?o\b";

/// Whether the normalisation `name` is on. `PARITY_UNMASK=<name>[,<name>...]` (or `all`) turns
/// normalisations off, so a Python-vs-Python run (`--py-vs-py`) shows each one is needed.
fn mask(name: &str) -> bool {
    static OFF: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    let off = OFF.get_or_init(|| {
        std::env::var("PARITY_UNMASK")
            .unwrap_or_default()
            .split(',')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    });
    !off.iter().any(|o| o == name || o == "all")
}

/// `--py-vs-py`: run the Python reference on both sides (evidence for the normalisations).
static PY_VS_PY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The only volatile parts tolerated in error messages: npm's timestamped debug-log path, pip
/// temp-dir names, uv's build temp dirs and uv's elapsed-time figures.
fn normalise_message(m: &str) -> String {
    let re = regex::Regex::new(r"_logs/[0-9T_:.Z-]+-debug-[0-9]+\.log").expect("regex");
    let m = if mask("log-ts") {
        re.replace_all(m, "_logs/<TS>-debug.log")
    } else {
        m.into()
    };
    let pip = regex::Regex::new(PIP_TMP).expect("regex");
    let m = if mask("pip-tmp") {
        pip.replace_all(&m, "<PIP-TMP>").into_owned()
    } else {
        m.into_owned()
    };
    // uv's per-build temp dirs (Rust `tempfile` names) under its cache, quoted in build failures.
    let uv = regex::Regex::new(r"builds-v0/\.tmp[A-Za-z0-9]{6}").expect("regex");
    let m = if mask("uv-tmp") {
        uv.replace_all(&m, "builds-v0/<UV-TMP>").into_owned()
    } else {
        m
    };
    // uv's progress lines carry elapsed times ("Resolved 1 package in 62ms").
    let uv_time = regex::Regex::new(
        r"((?:Resolved|Prepared|Installed|Uninstalled|Audited|Built|Downloaded) [0-9]+ packages? in )[0-9.]+(?:µs|ms|s)",
    )
    .expect("regex");
    let m = if mask("uv-time") {
        uv_time.replace_all(&m, "${1}<T>").into_owned()
    } else {
        m
    };
    let took = regex::Regex::new(r"BUILD (FAILED|SUCCESSFUL) in (?:\d+h )?(?:\d+m )?\d+m?s")
        .expect("regex");
    let m = if mask("gradle-time") {
        took.replace_all(&m, "BUILD $1 in <T>").into_owned()
    } else {
        m
    };
    if mask("cargo-order") {
        sort_cargo_progress(&m)
    } else {
        m
    }
}

/// uv's `uv_cache.json` in a local package's dist-info is its cache-freshness record: wall-clock
/// timestamps of when uv saw the source tree, different Python vs Python. Its timestamps (and so
/// its RECORD hash) are volatile; the rest of the file is compared.
fn is_uv_cache_info(name: &str) -> bool {
    name == "uv_cache.json"
}

fn mask_uv_cache_info(bytes: &[u8]) -> Vec<u8> {
    regex::bytes::Regex::new(r#"_since_epoch":[0-9]+"#)
        .expect("regex")
        .replace_all(bytes, &b"_since_epoch\":<T>"[..])
        .into_owned()
}

fn contains(bytes: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && bytes.windows(needle.len()).any(|w| w == needle)
}

/// Object keys sorted at every level (serde_json keeps insertion order in this workspace).
fn sort_json_keys(v: Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut entries: Vec<(String, Value)> = m.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(k, v)| (k, sort_json_keys(v)))
                    .collect(),
            )
        }
        Value::Array(a) => Value::Array(a.into_iter().map(sort_json_keys).collect()),
        other => other,
    }
}

/// cargo prints `   Compiling <crate>` (and similar) as its parallel jobs start, in an order that
/// differs between two runs of the same build; those lines are compared as a sorted block in
/// front of the rest, which keeps its order.
fn sort_cargo_progress(m: &str) -> String {
    let re = regex::Regex::new(
        r"^\s*(Compiling|Checking|Downloaded|Downloading|Updating|Locking|Adding|Blocking|Building) ",
    )
    .expect("regex");
    let (mut progress, rest): (Vec<&str>, Vec<&str>) = m.split('\n').partition(|l| re.is_match(l));
    if progress.is_empty() {
        return m.to_string();
    }
    progress.sort_unstable();
    progress.extend(rest);
    progress.join("\n")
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
/// Go executables: see [`normalise_go_elf`].
fn normalise_content(bytes: &[u8], root: &[u8]) -> Vec<u8> {
    if mask("go-elf") {
        if let Some(b) = normalise_go_elf(bytes, root) {
            return b;
        }
    }
    if !has_pip_tmp(bytes) {
        // A native build under the root (a gem's C extension, compiled in `vendor/bundle`)
        // embeds the root in its DWARF, and its build-id is a hash over that: mask the build-id.
        // With DWARF, the build dirs' text is in it too: see [`normalise_native_elf`].
        let mut b = bytes.to_vec();
        if let Some(n) = normalise_native_elf(bytes, root).filter(|_| mask("native-elf")) {
            b = n;
        } else if contains(&b, root) && mask("elf-build-id") {
            mask_elf_sections(&mut b, false);
        }
        if !mask("gem-tmp") {
            return replace_bytes(&b, root, b"<ROOT>");
        }
        let b = replace_bytes(&b, root, b"<ROOT>");
        return regex::bytes::Regex::new(GEM_BUILD_TMP)
            .expect("regex")
            .replace_all(&b, &b"<BUILD-TMP>"[..])
            .into_owned();
    }
    // Mask first: the section table's offsets hold only before any replacement changes lengths.
    let mut b = bytes.to_vec();
    mask_elf_sections(&mut b, true);
    let b = replace_bytes(&b, root, b"<ROOT>");
    regex::bytes::Regex::new(PIP_TMP)
        .expect("regex")
        .replace_all(&b, &b"<PIP-TMP>"[..])
        .into_owned()
}

/// A Go ELF executable (it has a `.note.go.buildid`), compared as: the raw bytes up to its first
/// `.debug*` section, then every section from there on by name and content, the `.debug*` ones
/// decompressed (`SHF_COMPRESSED`, zlib); the root is replaced throughout. Without `-trimpath` Go
/// embeds the source root, so the zlib output and sizes, and the offsets of the sections laid out
/// after it (`.symtab`, `.strtab`, ...), follow from the root's text; the compressed bytes and
/// those `sh_offset`/`sh_size` header fields are what is left out. When the root occurs anywhere
/// (raw or decompressed), both build IDs (`.note.go.buildid` and the `.note.gnu.build-id` derived
/// from it) are zeroed too: they hash the build's inputs, paths included. Evidence
/// (r4-builders-c.md): two Python builds of one project at two roots differ only there and their
/// decompressed DWARF is equal after replacing the root; at the same root, or with `-trimpath` at
/// two roots, the files are byte-identical.
fn normalise_go_elf(bytes: &[u8], root: &[u8]) -> Option<Vec<u8>> {
    use std::io::Read;
    if !bytes.starts_with(b"\x7fELF") || bytes.get(4) != Some(&2) || bytes.get(5) != Some(&1) {
        return None;
    }
    let at = |o: usize, n: usize| -> Option<usize> {
        let s = bytes.get(o..o + n)?;
        Some(
            s.iter()
                .rev()
                .fold(0usize, |acc, b| (acc << 8) | *b as usize),
        )
    };
    let (shoff, shentsize, shnum, shstrndx) =
        (at(0x28, 8)?, at(0x3A, 2)?, at(0x3C, 2)?, at(0x3E, 2)?);
    let header = |i: usize| shoff + i * shentsize;
    let strtab = at(header(shstrndx) + 0x18, 8)?;
    // (header offset, name, type, flags, offset, size)
    let mut sections = Vec::new();
    for i in 0..shnum {
        let h = header(i);
        let tail = bytes.get(strtab + at(h, 4)?..)?;
        let name = tail[..tail.iter().position(|c| *c == 0)?].to_vec();
        sections.push((
            h,
            name,
            at(h + 4, 4)?,
            at(h + 8, 8)?,
            at(h + 0x18, 8)?,
            at(h + 0x20, 8)?,
        ));
    }
    if !sections.iter().any(|s| s.1 == b".note.go.buildid") {
        return None;
    }
    const SHT_NOBITS: usize = 8;
    const SHF_COMPRESSED: usize = 0x800;
    let is_debug = |name: &[u8]| name.starts_with(b".debug");
    // Everything from the first compressed section on can shift with its size.
    let shifting_from = sections
        .iter()
        .filter(|s| is_debug(&s.1) && s.2 != SHT_NOBITS)
        .map(|s| s.4)
        .min()
        .unwrap_or(bytes.len())
        .min(bytes.len());
    let mut head = bytes[..shifting_from].to_vec();
    let mut tail = Vec::new();
    let mut ids = Vec::new();
    for (h, name, kind, flags, off, size) in &sections {
        let range = *off..(off + size).min(bytes.len());
        if *kind != SHT_NOBITS && *off >= shifting_from {
            // Compared by name and content, not by position.
            let raw = bytes.get(range.clone())?;
            let mut data = raw.to_vec();
            if is_debug(name) && flags & SHF_COMPRESSED != 0 {
                // Elf64_Chdr is 24 bytes; the zlib stream follows.
                data.clear();
                flate2::read::ZlibDecoder::new(raw.get(24..)?)
                    .read_to_end(&mut data)
                    .ok()?;
            }
            tail.extend_from_slice(name);
            tail.push(0);
            tail.extend(replace_bytes(&data, root, b"<ROOT>"));
            // sh_offset, and sh_size for the compressed ones, in the header table.
            if let Some(f) = head.get_mut(h + 0x18..h + 0x20) {
                f.fill(0);
            }
            if is_debug(name) {
                if let Some(f) = head.get_mut(h + 0x20..h + 0x28) {
                    f.fill(0);
                }
            }
        } else if name == b".note.go.buildid" || name == b".note.gnu.build-id" {
            ids.push(range);
        }
    }
    if contains(bytes, root) || contains(&tail, b"<ROOT>") {
        for r in ids {
            if let Some(f) = head.get_mut(r) {
                f.fill(0);
            }
        }
    }
    let mut out = replace_bytes(&head, root, b"<ROOT>");
    out.extend(tail);
    Some(out)
}

/// A native (non-Go) 64-bit little-endian ELF with DWARF, compared section by section: the ELF
/// header (minus `e_shoff`) and program headers as they are (the load layout), then each
/// section's name, type, flags and address, and for the non-debug ones its size and content with
/// the root replaced, in table order. Left out: the size and content of `.debug*` sections
/// (compressed DWARF, whose bytes follow from the build dirs' text), the `.note.gnu.build-id`
/// content (a hash over all of it), and the file offsets (they shift with the DWARF sizes).
/// Evidence (fix-r4-builders.md): two builds of `bigdecimal-4.1.3` by one ruby differ only in
/// `.note.gnu.build-id` and `.debug_line_str`; code, data, symbols and relocations are equal.
/// `None` for anything else (no `.debug*` section, not ELF64 LE, a Go binary).
fn normalise_native_elf(bytes: &[u8], root: &[u8]) -> Option<Vec<u8>> {
    if !bytes.starts_with(b"\x7fELF") || bytes.get(4) != Some(&2) || bytes.get(5) != Some(&1) {
        return None;
    }
    let at = |o: usize, n: usize| -> Option<usize> {
        let s = bytes.get(o..o + n)?;
        Some(
            s.iter()
                .rev()
                .fold(0usize, |acc, b| (acc << 8) | *b as usize),
        )
    };
    let (phoff, phentsize, phnum) = (at(0x20, 8)?, at(0x36, 2)?, at(0x38, 2)?);
    let (shoff, shentsize, shnum, shstrndx) =
        (at(0x28, 8)?, at(0x3A, 2)?, at(0x3C, 2)?, at(0x3E, 2)?);
    let strtab = at(shoff + shstrndx * shentsize + 0x18, 8)?;
    let mut out = bytes.get(..0x40)?.to_vec();
    out[0x28..0x30].fill(0); // e_shoff
    out.extend_from_slice(bytes.get(phoff..phoff + phnum * phentsize)?);
    let mut has_debug = false;
    const SHT_NOBITS: usize = 8;
    for i in 0..shnum {
        let h = shoff + i * shentsize;
        let tail = bytes.get(strtab + at(h, 4)?..)?;
        let name = &tail[..tail.iter().position(|c| *c == 0)?];
        if name == b".note.go.buildid" {
            return None;
        }
        let (kind, flags, addr, off, size) = (
            at(h + 4, 4)?,
            at(h + 8, 8)?,
            at(h + 0x10, 8)?,
            at(h + 0x18, 8)?,
            at(h + 0x20, 8)?,
        );
        out.extend_from_slice(name);
        out.push(0);
        for v in [kind, flags, addr] {
            out.extend(v.to_le_bytes());
        }
        if name.starts_with(b".debug") {
            has_debug = true;
            continue;
        }
        out.extend(size.to_le_bytes());
        if kind == SHT_NOBITS {
            continue;
        }
        let data = bytes.get(off..off + size)?;
        if name == b".note.gnu.build-id" {
            out.extend(std::iter::repeat_n(0u8, data.len()));
        } else {
            out.extend(replace_bytes(data, root, b"<ROOT>"));
        }
    }
    has_debug.then_some(out)
}

/// Zero `.note.gnu.build-id`, and `.debug*` too when `debug`, in a 64-bit little-endian ELF
/// (Linux x86_64/arm64).
fn mask_elf_sections(b: &mut [u8], debug: bool) {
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
        if kind != SHT_NOBITS
            && ((debug && name.starts_with(b".debug")) || name == b".note.gnu.build-id")
        {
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
/// name (see [`normalise_content`]) or the side's root (a local package's `direct_url.json`),
/// that hash is masked: the file itself is compared after normalisation, and its hash only
/// reflects the dir name. For uv's `uv_cache.json` the size is also taken after masking its
/// timestamps (r15): a `nanos_since_epoch` below 10^8 has fewer digits, so the raw size differs
/// between two builds a few ms apart (r14: 194 vs 190 bytes, analysis/r15-m3-isolation.md).
fn normalise_record(record: &[u8], site: &Path, root: &[u8]) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(record) else {
        return record.to_vec();
    };
    text.split_inclusive('\n')
        .map(|line| {
            let mut f: Vec<String> = line.splitn(3, ',').map(str::to_string).collect();
            let uv_cache = is_uv_cache_info(f[0].rsplit('/').next().unwrap_or(""));
            if f.len() == 3
                && fs::read(site.join(&f[0]))
                    .map(|b| has_pip_tmp(&b) || contains(&b, root))
                    .unwrap_or(false)
                || uv_cache
            {
                f[1] = "<pip-tmp-hash>".into();
            }
            if f.len() == 3 && uv_cache && mask("uv-cache") {
                // A RECORD size that is not the file's real length stays as written, so the
                // wrong size shows.
                if let Ok(b) = fs::read(site.join(&f[0])) {
                    if f[2].trim_end() == b.len().to_string() {
                        let end = &f[2][f[2].trim_end().len()..];
                        f[2] = format!("{}{end}", mask_uv_cache_info(&b).len());
                    }
                }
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

/// The `ruby` on PATH has its C headers (`RbConfig::CONFIG["rubyhdrdir"]/ruby.h`), so mkmf can
/// build a native gem as upstream's tests do. No RUBYOPT patch: a Ruby installed with headers.
fn ruby_has_headers() -> bool {
    static HAS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *HAS.get_or_init(|| {
        Command::new("ruby")
            .args([
                "-rrbconfig",
                "-e",
                "exit File.exist?(File.join(RbConfig::CONFIG['rubyhdrdir'], 'ruby.h'))",
            ])
            .env_remove("RUBYOPT")
            .status()
            .is_ok_and(|s| s.success())
    })
}

fn run_python(py: &[PathBuf], req: &str, env: &[(&str, &str)]) -> (String, i32) {
    let mut child = Command::new(&py[0])
        .args(&py[1..])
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
    // Restore what was there before: removing a pre-existing variable (`PATH`, `JAVA_HOME`)
    // would change every later case on both sides.
    let saved: Vec<_> = env.iter().map(|(k, _)| (*k, std::env::var_os(k))).collect();
    for (k, v) in env {
        std::env::set_var(k, v);
    }
    let resp = lambda_builders::rpc::handle_request(req);
    for (k, old) in saved {
        match old {
            Some(v) => std::env::set_var(k, v),
            None => std::env::remove_var(k),
        }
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
    // rustc's incremental session dirs (debug builds) are named `s-<time>-<random>` per
    // compilation, and the `query-cache.bin` in them differs between two runs of the same build.
    let in_incremental = prefix.contains("/incremental/") && !prefix.ends_with("/incremental/");
    let session =
        regex::Regex::new(r"^s-[0-9a-z]+-[0-9a-z]+(-[0-9a-z]+)?(\.lock)?$").expect("regex");
    for n in names {
        let p = dir.join(&n);
        let name = key_name(&n);
        let name = if in_incremental {
            session.replace(&name, "s-<SESSION>$2").into_owned()
        } else {
            name
        };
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
                bytes = normalise_record(&bytes, dir.parent().unwrap_or(dir), &root_b);
            }
            // A timestamp-based `.pyc` (PEP 552 flags 0) stores its source's mtime in bytes
            // 8..12: the time pip unpacked the `.py`, so two runs of the same Python build differ
            // there (and only there, r4-builders-c.md). The source size in 12..16 is kept.
            if mask("pyc-mtime")
                && name.ends_with(".pyc")
                && bytes.len() >= 16
                && bytes[4..8] == [0; 4]
            {
                bytes[8..12].fill(0);
            }
            // cargo writes this cache from a HashMap: the same entries in a varying order.
            if name == ".rustc_info.json" && mask("rustc-info") {
                if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                    bytes = sort_json_keys(v).to_string().into_bytes();
                }
            }
            if name == "query-cache.bin" && prefix.contains("/incremental/") && mask("query-cache")
            {
                bytes.clear();
            }
            if is_uv_cache_info(&name) && mask("uv-cache") {
                bytes = mask_uv_cache_info(&bytes);
            }
            let hash = |b: &[u8]| {
                let mut h = DefaultHasher::new();
                h.write(&normalise_content(b, &root_b));
                h.finish()
            };
            let mut masked = bytes.clone();
            let is_archive = mask("archive-ts")
                && [".jar", ".zip", ".nupkg"].iter().any(|e| name.ends_with(e))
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
    // After the setup too: removing or adding a file stamps its directory with the current time.
    sync_dir_mtimes(&src, &side.testdata());
}

/// Give every copied directory its source's mtime, so both sides start from identical inputs:
/// uv records a local package's source-dir mtime in the installed `uv_cache.json`.
fn sync_dir_mtimes(src: &Path, dst: &Path) {
    for name in listdir_os(src).unwrap_or_default() {
        let (s, d) = (src.join(&name), dst.join(&name));
        if fs::symlink_metadata(&s).is_ok_and(|m| m.is_dir()) {
            sync_dir_mtimes(&s, &d);
        }
    }
    if let Ok(m) = fs::metadata(src) {
        let _ = filetime::set_file_mtime(dst, filetime::FileTime::from_last_modification_time(&m));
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
    py: &[PathBuf],
) -> (Outcome, Outcome, Snapshot, Snapshot) {
    let python = |r: &str| run_python(py, r, &case.env);
    let rust = |r: &str| {
        if PY_VS_PY.load(std::sync::atomic::Ordering::Relaxed) {
            run_python(py, r, &case.env)
        } else {
            run_rust(r, &case.env)
        }
    };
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

/// This run's own `GRADLE_USER_HOME`, `<work>/gradle-home`, made afresh (r15). Gradle keeps its
/// daemon registry there, and a daemon outlives the build that started it (3 h idle). Once the
/// agent sandbox a daemon was started in is gone, every `open(2)` it makes fails with ENOSYS, yet
/// it stays registered as idle in the shared `~/.gradle`, and the next build of that Gradle version
/// is handed to it and fails with "java.io.IOException: Function not implemented"
/// (analysis/r15-m3-isolation.md). No other run's daemon is registered in this home.
///
/// Seeded from `seed` (the user's Gradle home) by copy-on-write copies (`cp --reflink=auto`)
/// of the wrapper dists and the dependency cache (`caches/modules-2`, without its lock file and GC
/// state, as Gradle documents for copying it), so no distribution is downloaded again and nothing
/// writes to `seed`. Daemons stay on (a warm daemon builds in ~0.6 s, a `--no-daemon` build takes
/// ~4 s), with a 10 min idle timeout; making this stops daemons a previous run left on the home,
/// and dropping it stops the ones this run started (`stop_daemons`).
///
/// Linux/GNU only: the daemon sweep reads `/proc/<pid>/cwd`, and the seeding runs GNU
/// `cp -a --reflink=auto`. Without `/proc` the sweep stops nothing (it prints that it cannot
/// list `/proc`), and only the 10 min idle timeout stops the daemons.
struct GradleHome(PathBuf);

impl GradleHome {
    fn new(work: &Path, seed: Option<&Path>) -> Self {
        let home = work.join("gradle-home");
        // A previous run that never reached `Drop` (Ctrl-C, SIGKILL, a timeout) can leave live
        // daemons on this home; stop them first, or they write into the new home as they stop.
        stop_daemons(&home);
        match fs::remove_dir_all(&home) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                panic!("removing the old gradle home {}: {e}", home.display())
            }
            _ => {}
        }
        assert!(
            !home.join("daemon").exists(),
            "{} still exists after removing the old gradle home",
            home.join("daemon").display()
        );
        fs::create_dir_all(home.join("caches")).expect("mkdir gradle home");
        for (from, to) in [("wrapper", ""), ("caches/modules-2", "caches")] {
            let Some(from) = seed.map(|s| s.join(from)).filter(|f| f.is_dir()) else {
                continue;
            };
            let st = Command::new("cp")
                .args(["-a", "--reflink=auto"])
                .arg(&from)
                .arg(home.join(to))
                .status()
                .expect("cp");
            assert!(st.success(), "seeding {} failed", from.display());
        }
        for f in ["modules-2.lock", "gc.properties"] {
            let _ = fs::remove_file(home.join("caches/modules-2").join(f));
        }
        fs::write(
            home.join("gradle.properties"),
            "org.gradle.daemon.idletimeout=600000\n",
        )
        .expect("write gradle.properties");
        Self(home)
    }
}

impl Drop for GradleHome {
    /// Stop the daemons this run started, so none outlives the run.
    fn drop(&mut self) {
        stop_daemons(&self.0);
    }
}

/// SIGTERM every process whose cwd is under `<home>/daemon` (a daemon runs in
/// `daemon/<version>`), and wait up to 30 s for them to exit, so none writes into a home that is
/// about to be deleted or made afresh.
fn stop_daemons(home: &Path) {
    let daemons = home.join("daemon");
    let mut pids = Vec::new();
    // Only the numeric entries are processes (not `self`, `thread-self`, `meminfo`, ...).
    let all = listdir_os(Path::new("/proc")).unwrap_or_else(|e| {
        eprintln!(
            "cannot list /proc ({e}): gradle daemons under {} not stopped",
            daemons.display()
        );
        Vec::new()
    });
    for pid in all.iter().filter(|p| {
        p.to_str()
            .is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit()))
    }) {
        let proc = Path::new("/proc").join(pid);
        // shortcut: the pid could be reused between this cwd read and the kill (the time to
        // spawn `kill`, a few ms); not worth a pidfd for a test harness, whose own uid owns
        // every process it can read the cwd of.
        if fs::read_link(proc.join("cwd")).is_ok_and(|c| c.starts_with(&daemons)) {
            let _ = Command::new("kill").arg(pid).status();
            pids.push(proc);
        }
    }
    for _ in 0..300 {
        pids.retain(|p| p.join("cwd").exists());
        if pids.is_empty() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    // Not a failure of the run, but a leak the log must show.
    for p in pids {
        let cwd = fs::read_link(p.join("cwd")).unwrap_or_default();
        eprintln!(
            "gradle daemon {} still alive 30 s after SIGTERM, cwd {}",
            p.display(),
            cwd.display()
        );
    }
}

/// The Python reference's command line: `--python-builder <path>` as given, else the
/// `python3` on PATH (resolved now, before any case changes PATH) running
/// `tests/oracle/lambda_builders_oracle.py`, which imports aws-lambda-builders from the
/// `--upstream` checkout and exits unless it is 1.71.0 from there. The `lambda-builders`
/// console script on PATH imported whatever site-packages held.
fn find_python_builder(explicit: Option<PathBuf>, upstream: &Path) -> Vec<PathBuf> {
    if let Some(p) = explicit {
        return vec![p];
    }
    let python = which("python3", &[])
        .into_iter()
        .next()
        .expect("python3 on PATH (runs the Python reference)");
    let checkout = fs::canonicalize(upstream).expect("--upstream checkout");
    vec![
        python,
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/oracle/lambda_builders_oracle.py"),
        checkout.parent().expect("upstream dir").to_path_buf(),
    ]
}

/// Cases whose expected outcome is an error, with the JSON-RPC code: upstream's tests assert the
/// failure (`assertRaises`), or the case is an option/validation error by design. Any other case
/// whose Python reference returns an error is not a match even when Rust fails the same way: a
/// rate limit (`429`), a DNS failure or a missing tool fails both sides alike, and must not count.
const EXPECTED_ERRORS: &[(&str, &str, i64)] = &[
    (
        "CustomMakeBuilder",
        "makefile-in-different-working-directory",
        400,
    ),
    ("CustomMakeBuilder", "makefile-root+missing-makefile", 400),
    (
        "CustomMakeBuilder",
        "makefile-root+missing-working-directory",
        400,
    ),
    ("CustomMakeBuilder", "makefile-root+no-logical-id", 400),
    ("CustomMakeBuilder", "makefile-root+unknown-target", 400),
    ("GoModulesBuilder", "broken-deps", 400),
    ("GoModulesBuilder", "no-deps+no-handler", 500),
    ("JavaGradleWorkflow", "gradle-java11-with-deps-broken", 400),
    ("JavaGradleWorkflow", "gradle-java17-with-deps-broken", 400),
    ("JavaGradleWorkflow", "gradle-java21-with-deps-broken", 400),
    ("JavaGradleWorkflow", "gradle-java8-with-deps-broken", 400),
    ("JavaMavenWorkflow", "maven-java11-with-deps-broken", 400),
    ("JavaMavenWorkflow", "maven-java17-with-deps-broken", 400),
    ("JavaMavenWorkflow", "maven-java21-with-deps-broken", 400),
    ("JavaMavenWorkflow", "maven-java8-with-deps-broken", 400),
    ("NodejsNpmBuilder", "broken-deps", 400),
    ("NodejsNpmBuilder", "npm-deps+nodejs12.x", 400),
    ("NodejsNpmBuilder", "npm-workspaces", 400),
    ("NodejsNpmBuilder", "npm-workspaces+monorepo-flag", 400),
    (
        "NodejsNpmEsbuildBuilder",
        "with-deps-esbuild+bad-option",
        400,
    ),
    (
        "NodejsNpmEsbuildBuilder",
        "with-deps-esbuild+no-options",
        400,
    ),
    (
        "NodejsNpmEsbuildBuilder",
        "with-deps-no-node_modules+no-download",
        500,
    ),
    ("PythonPipBuilder", "invalid-requirement", 400),
    ("PythonPipBuilder", "numpy+python3.99", 400),
    ("PythonPipBuilder", "numpy+sparc", 400),
    ("PythonPipBuilder", "py-unknown-package", 400),
    ("PythonUvBuilder", "inflate", 400),
    ("PythonUvBuilder", "invalid+python3.13", 400),
    ("PythonUvBuilder", "opts+bad-option", 400),
    ("PythonUvBuilder", "prune+not-locked", 400),
    ("PythonUvBuilder", "prune+on-requirements", 400),
    ("PythonUvBuilder", "prune+project-itself", 400),
    (
        "PythonUvBuilder",
        "requirements-simple+no-download+deps-dir",
        400,
    ),
    ("PythonUvBuilder", "uv.lock-as-manifest", 400),
    ("PythonUvBuilder", "wrapt+python3.13", 400),
    ("RubyBundlerBuilder", "broken-deps", 400),
    ("RustCargoLambdaBuilder", "fail", 400),
    ("RustCargoLambdaBuilder", "multi-binary+no-handler", 400),
    // review r4: every r4 workflow with no tools on PATH (`missing_tool_cases`)
    ("RubyBundlerBuilder", "missing-tool", 400),
    ("NodejsNpmEsbuildBuilder", "missing-tool", 500),
    ("PythonUvBuilder", "missing-tool", 400),
    ("JavaGradleWorkflow", "missing-tool", 400),
    ("JavaMavenWorkflow", "missing-tool", 400),
    ("DotnetCliPackageBuilder", "missing-tool", 400),
    ("GoModulesBuilder", "missing-tool", 400),
    ("RustCargoLambdaBuilder", "missing-tool", 400),
    ("CustomMakeBuilder", "missing-tool", 400),
];

fn main() {
    let mut args = std::env::args().skip(1);
    let mut upstream = None;
    let mut python = None;
    let mut only: Option<String> = None;
    let mut keep = false;
    let mut exact = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--upstream" => upstream = args.next().map(PathBuf::from),
            "--python-builder" => python = args.next().map(PathBuf::from),
            "--only" => only = args.next(),
            "--keep" => keep = true,
            "--exact" => exact = true,
            "--py-vs-py" => PY_VS_PY.store(true, std::sync::atomic::Ordering::Relaxed),
            other => panic!("unknown argument {other}"),
        }
    }
    let upstream = upstream.expect("--upstream <aws-lambda-builders checkout> is required");
    // Never reach a real AWS account: both sides (the Python reference is a child process,
    // the Rust side runs in this one) see dummy credentials, no IMDS, no AWS config or
    // credentials file and no profile, whatever the calling shell had.
    for k in [
        "AWS_PROFILE",
        "AWS_DEFAULT_PROFILE",
        "AWS_SESSION_TOKEN",
        "AWS_SECURITY_TOKEN",
        "AWS_ROLE_ARN",
        "AWS_WEB_IDENTITY_TOKEN_FILE",
        "AWS_CONTAINER_CREDENTIALS_FULL_URI",
        "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
    ] {
        std::env::remove_var(k);
    }
    for (k, v) in [
        ("AWS_ACCESS_KEY_ID", "testing"),
        ("AWS_SECRET_ACCESS_KEY", "testing"),
        ("AWS_EC2_METADATA_DISABLED", "true"),
        ("AWS_CONFIG_FILE", "/dev/null"),
        ("AWS_SHARED_CREDENTIALS_FILE", "/dev/null"),
    ] {
        std::env::set_var(k, v);
    }
    let work = std::env::var_os("KIROCREW_SCRATCH")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("lb-parity");
    fs::create_dir_all(&work).expect("work dir");
    // Canonical, so tools that embed or compare the real path see the root as the harness spells
    // it: a C compiler's DWARF (ruby gems), upstream gradle's build-dir lookup (`/home` ->
    // `/local/home` would leave both sides with empty artifacts), and `go`'s module root check.
    let work = fs::canonicalize(&work).expect("canonical work dir");
    let py = find_python_builder(python, &upstream);
    let shown: Vec<_> = py.iter().map(|p| p.display().to_string()).collect();
    println!("reference: {}", shown.join(" "));
    // Bundler, for both sides alike: `bundle install` (before `deployment true`) installs into
    // GEM_HOME, root-owned for a system Ruby; and with no Gemfile, `bundle config set --local`
    // falls back to the nearest ancestor `.bundle` dir (`~/.bundle` once bundler made its cache
    // there) and writes `deployment true` into the user-global config. Keep both in the work dir.
    for (var, dir) in [
        ("GEM_HOME", "gem-home"),
        ("BUNDLE_USER_HOME", "bundle-home"),
    ] {
        if std::env::var_os(var).is_none() {
            std::env::set_var(var, work.join(dir));
        }
    }
    // A CARGO_TARGET_DIR the caller set to build this harness (`make parity-builders` with an
    // on-disk target dir) is not for the cases: both tools honour it as cargo does, so every
    // rust_cargo fixture of both sides would build into that one dir. Upstream's tests run
    // with none set.
    std::env::remove_var("CARGO_TARGET_DIR");
    // Gradle, for both sides alike: this run's own GRADLE_USER_HOME (see `GradleHome`).
    let seed = std::env::var_os("GRADLE_USER_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".gradle")));
    let gradle = GradleHome::new(&work, seed.as_deref());
    std::env::set_var("GRADLE_USER_HOME", &gradle.0);

    let mut per_workflow: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    let mut projects: BTreeMap<(&str, String), bool> = BTreeMap::new();
    let mut diffs: Vec<String> = Vec::new();
    for case in cases() {
        if only.as_ref().is_some_and(|o| {
            if exact {
                !o.split(',').any(|n| n == case.name)
            } else {
                !case.name.contains(o.as_str()) && !case.workflow.contains(o.as_str())
            }
        }) {
            continue;
        }
        // review r4 F5: without ruby.h, bigdecimal's native build cannot run as upstream ships
        // it; such a run is the host, never a match. Install a Ruby with headers (mise).
        let refused = case.workflow == "RubyBundlerBuilder"
            && case.source == "with-deps"
            && case.download
            && !ruby_has_headers();
        let dir = work.join(case.name.replace(['+', '/'], "_"));
        let (po, ro, ps, rs) = if refused {
            let o: Outcome = (0, 0, String::new());
            (o.clone(), o, Snapshot::new(), Snapshot::new())
        } else {
            run_case(&case, &dir, &upstream, &py)
        };
        let mut problems = Vec::new();
        if refused {
            problems.push(
                "not run: the ruby on PATH has no ruby.h (rubyhdrdir), so native gems cannot build"
                    .to_string(),
            );
        }
        if po != ro {
            problems.push(format!("outcome: python={po:?} rust={ro:?}"));
        }
        let expected = EXPECTED_ERRORS
            .iter()
            .find(|(w, n, _)| *w == case.workflow && *n == case.name)
            .map(|e| e.2);
        let mut env_fail = refused;
        match expected {
            None if po.1 != 0 => {
                env_fail = po == ro;
                let msg: String = po.2.chars().take(300).collect();
                problems.push(format!(
                    "unexpected error {} from the Python reference (not counted as a match): {msg}",
                    po.1
                ));
            }
            Some(code) if po.1 != code => {
                problems.push(format!("expected error {code}, python gave {}", po.1));
            }
            _ => {}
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
        let status = if ok {
            "MATCH"
        } else if env_fail {
            "BOTH-FAIL"
        } else {
            "DIFF "
        };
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
            } else if case.workflow == "PythonPipBuilder" || case.workflow == "PythonUvBuilder" {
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
    // `exit` runs no destructors.
    drop(gradle);
    if !diffs.is_empty() {
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `cc -g -shared` of one C file under `<dir>/src`, DWARF compressed as mkmf's gem builds are.
    fn build_so(dir: &Path, body: &str) -> Option<Vec<u8>> {
        let src = dir.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("ext.c"), body).unwrap();
        let ok = Command::new("cc")
            .args([
                "-g",
                "-O2",
                "-fPIC",
                "-shared",
                "-Wl,--compress-debug-sections=zlib",
            ])
            .args(["-o", "ext.so", "ext.c"])
            .current_dir(&src)
            .status()
            .is_ok_and(|s| s.success());
        ok.then(|| fs::read(src.join("ext.so")).unwrap())
    }

    /// F5a (review r4): two builds of one extension at two roots differ in their DWARF and
    /// build-id only; the section-wise comparison sees them equal, and still sees a changed byte
    /// in `.text`, `.rodata` or the symbol table.
    #[test]
    fn native_elf_masks_dwarf_and_build_id_only() {
        let t = tempfile::tempdir().unwrap();
        let (ra, rb) = (t.path().join("rootA"), t.path().join("rootB-longer"));
        let c = "const char *msg(void) { return \"hello\"; }\nint add(int a, int b) { return a + b; }\n";
        let (Some(a), Some(b)) = (build_so(&ra, c), build_so(&rb, c)) else {
            assert!(
                std::env::var_os("SAM_RS_STRICT").is_none_or(|v| v != "1"),
                "SAM_RS_STRICT=1 and cc cannot build a shared object"
            );
            eprintln!("SKIP: cc cannot build a shared object");
            return;
        };
        assert_ne!(
            a, b,
            "the raw builds must differ for this test to mean anything"
        );
        let root = |r: &Path| r.display().to_string().into_bytes();
        let na = normalise_native_elf(&a, &root(&ra)).expect("an ELF with DWARF");
        let nb = normalise_native_elf(&b, &root(&rb)).expect("an ELF with DWARF");
        assert_eq!(na, nb);
        // Inject a real difference: "hello" -> "jello" in .rodata.
        let i = b.windows(5).position(|w| w == b"hello").unwrap();
        let mut b2 = b.clone();
        b2[i] = b'j';
        assert_ne!(na, normalise_native_elf(&b2, &root(&rb)).unwrap());
        // Not an ELF, or a stripped one: left to the other rules.
        assert!(normalise_native_elf(b"not an elf", b"/x").is_none());
    }

    /// r15: two RECORDs whose `uv_cache.json` timestamps differ in digit count (so in size and
    /// hash) normalise equal; a size change in any other line is still seen.
    #[test]
    fn record_masks_uv_cache_size_only() {
        let t = tempfile::tempdir().unwrap();
        let cache = |n: &str| {
            format!(
                r#"{{"timestamp":{{"secs_since_epoch":1796123831,"nanos_since_epoch":{n}}},"directories":{{"src":{{"secs_since_epoch":1796123831,"nanos_since_epoch":{n}}}}}}}"#
            )
        };
        // `init_nanos` goes into `lib/__init__.py`, written to disk so the size rule really
        // reads it (review F6): its timestamp-like text masks equal, so only a mask on the
        // uv_cache.json line alone keeps its size difference visible.
        let side = |name: &str, nanos: &str, init_nanos: &str| {
            let site = t.path().join(name);
            let di = site.join("lib-0.1.0.dist-info");
            fs::create_dir_all(&di).unwrap();
            let c = cache(nanos);
            fs::write(di.join("uv_cache.json"), &c).unwrap();
            let init = format!("T = {{\"nanos_since_epoch\":{init_nanos}}}\n");
            fs::create_dir_all(site.join("lib")).unwrap();
            fs::write(site.join("lib/__init__.py"), &init).unwrap();
            let record = format!(
                "lib/__init__.py,sha256=AAA,{}\nlib-0.1.0.dist-info/uv_cache.json,sha256={nanos},{}\nlib-0.1.0.dist-info/RECORD,,\n",
                init.len(),
                c.len()
            );
            normalise_record(record.as_bytes(), &site, b"/no-root")
        };
        let (a, b) = (
            side("a", "788986048", "788986048"),
            side("b", "4986070", "788986048"),
        );
        assert_eq!(String::from_utf8_lossy(&a), String::from_utf8_lossy(&b));
        assert!(String::from_utf8_lossy(&a).contains("uv_cache.json,<pip-tmp-hash>,"));
        assert_ne!(
            String::from_utf8_lossy(&a),
            String::from_utf8_lossy(&side("c", "4986070", "4986070"))
        );
        // review F7: a uv_cache.json size that is not the file's real length is kept as written.
        let site = t.path().join("a");
        let real = cache("788986048").len();
        let wrong = format!("lib-0.1.0.dist-info/uv_cache.json,sha256=x,{}\n", real + 1);
        assert_eq!(
            String::from_utf8_lossy(&normalise_record(wrong.as_bytes(), &site, b"/no-root")),
            format!(
                "lib-0.1.0.dist-info/uv_cache.json,<pip-tmp-hash>,{}\n",
                real + 1
            )
        );
    }

    /// r15: the run's Gradle home starts with no daemon registry, holds copies of the seed's
    /// wrapper dists and dependency cache (minus its lock and GC state), and leaves the seed as
    /// it was.
    #[test]
    fn gradle_home_is_fresh_and_seeded_from_a_copy() {
        let t = tempfile::tempdir().unwrap();
        let (seed, work) = (t.path().join("seed"), t.path().join("work"));
        let files = [
            "wrapper/dists/gradle-7.4-bin/x/gradle-7.4-bin.zip.ok",
            "caches/modules-2/files-2.1/g/a.jar",
            "caches/modules-2/modules-2.lock",
            "caches/modules-2/gc.properties",
            "daemon/7.4/registry.bin",
        ];
        for f in files {
            fs::create_dir_all(seed.join(f).parent().unwrap()).unwrap();
            fs::write(seed.join(f), f).unwrap();
        }
        // A previous run's home, with its daemon registry.
        fs::create_dir_all(work.join("gradle-home/daemon/7.4")).unwrap();
        fs::write(work.join("gradle-home/daemon/7.4/registry.bin"), "old").unwrap();

        let home = GradleHome::new(&work, Some(&seed));
        let h = home.0.clone();
        assert_eq!(h, work.join("gradle-home"));
        assert_eq!(
            fs::read_to_string(h.join(files[0])).unwrap(),
            files[0],
            "wrapper dists copied"
        );
        assert_eq!(fs::read_to_string(h.join(files[1])).unwrap(), files[1]);
        for f in &files[2..] {
            assert!(!h.join(f).exists(), "{f} must not be in the run's home");
        }
        assert_eq!(
            fs::read_to_string(h.join("gradle.properties")).unwrap(),
            "org.gradle.daemon.idletimeout=600000\n"
        );
        drop(home);
        for f in files {
            assert_eq!(fs::read_to_string(seed.join(f)).unwrap(), f, "seed changed");
        }
        // No seed (no Gradle home on the host): an empty home.
        let bare = GradleHome::new(&work, None);
        assert!(!bare.0.join("wrapper").exists());
    }

    /// review F1/F2: a process whose cwd is under `<home>/daemon` is stopped both by `new` (one a
    /// previous run left behind) and by `Drop` (one this run started); a process outside the
    /// home is left alone.
    #[test]
    fn gradle_home_stops_only_its_own_daemons() {
        use std::os::unix::process::ExitStatusExt;
        let t = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(t.path()).unwrap();
        let (work, outside) = (root.join("work"), root.join("outside"));
        let sleep_in = |dir: &Path| {
            fs::create_dir_all(dir).unwrap();
            Command::new("sleep")
                .arg("60")
                .current_dir(dir)
                .spawn()
                .unwrap()
        };
        // The sweep returns once the process's `/proc/<pid>/cwd` is gone, which the kernel
        // drops (exit_fs) before the process becomes waitable (exit_notify): poll for the exit
        // instead of one `try_wait` (r16 fix pass: a single try_wait lost that race in a
        // per-commit gate on a loaded host).
        let stopped = |c: &mut std::process::Child| {
            let mut st = None;
            for _ in 0..100 {
                st = c.try_wait().unwrap();
                if st.is_some() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let st = st.expect("stopped by the sweep");
            assert_eq!(st.signal(), Some(15), "{st:?}");
        };
        let mut other = sleep_in(&outside);
        let mut left = sleep_in(&work.join("gradle-home/daemon/7.4"));
        let home = GradleHome::new(&work, None);
        stopped(&mut left);
        let mut ours = sleep_in(&home.0.join("daemon/8.0"));
        drop(home);
        stopped(&mut ours);
        assert!(other.try_wait().unwrap().is_none(), "outside the home");
        other.kill().unwrap();
        other.wait().unwrap();
    }
}
