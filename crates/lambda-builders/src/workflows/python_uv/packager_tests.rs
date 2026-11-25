//! Ports of `tests/unit/workflows/python_uv/{test_packager,test_utils}.py`. A scripted [`UvExec`]
//! stands in for upstream's mocked `run_uv_command` / `run_subprocess`.

use std::collections::VecDeque;
use std::fs;

use super::*;

#[derive(Debug, Clone, PartialEq)]
struct Call {
    args: Vec<String>,
    cwd: Option<PathBuf>,
    env_remove: Vec<String>,
}

/// `uv --version` and `uv cache dir` have fixed answers; every other uv call pops `script`
/// (default success with no output). `run` (compileall) answers `run_result`.
struct FakeUv {
    version: Option<String>,
    cache_dir: Option<String>,
    script: Mutex<VecDeque<Output>>,
    calls: Mutex<Vec<Call>>,
    runs: Mutex<Vec<Vec<String>>>,
    run_result: Output,
}

impl FakeUv {
    fn new(script: &[(i32, &str, &str)]) -> Self {
        Self {
            version: Some("0.9.9".into()),
            cache_dir: None,
            script: Mutex::new(
                script
                    .iter()
                    .map(|(rc, o, e)| (*rc, o.to_string(), e.to_string()))
                    .collect(),
            ),
            calls: Mutex::new(vec![]),
            runs: Mutex::new(vec![]),
            run_result: (0, String::new(), String::new()),
        }
    }
    fn version(mut self, v: Option<&str>) -> Self {
        self.version = v.map(str::to_string);
        self
    }
    /// Recorded calls other than `--version`.
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }
    fn commands(&self) -> Vec<String> {
        self.calls()
            .into_iter()
            .map(|c| c.args[0].clone())
            .collect()
    }
    fn call(&self, first: &str) -> Call {
        self.calls()
            .into_iter()
            .find(|c| c.args[0] == first)
            .unwrap_or_else(|| panic!("no {first} call in {:?}", self.calls()))
    }
}

impl UvExec for FakeUv {
    fn run_uv(&self, args: &[String], cwd: Option<&Path>, env_remove: &[&str]) -> Output {
        if args == ["--version"] {
            return match &self.version {
                Some(v) => (0, format!("uv {v}\n"), String::new()),
                None => (2, String::new(), "error".into()),
            };
        }
        self.calls.lock().unwrap().push(Call {
            args: args.to_vec(),
            cwd: cwd.map(Path::to_path_buf),
            env_remove: env_remove.iter().map(|s| s.to_string()).collect(),
        });
        if args[..2] == ["cache", "dir"] {
            return match &self.cache_dir {
                Some(d) => (0, format!("{d}\n"), String::new()),
                None => (2, String::new(), "error".into()),
            };
        }
        self.script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or((0, String::new(), String::new()))
    }
    fn run(&self, cmd: &[String]) -> Output {
        self.runs.lock().unwrap().push(cmd.to_vec());
        self.run_result.clone()
    }
}

fn builder(uv: &FakeUv) -> PythonUvDependencyBuilder<'_> {
    PythonUvDependencyBuilder {
        runner: UvRunner { uv },
        runtime: Some("python3.9".into()),
    }
}

fn arg_after<'a>(args: &'a [String], flag: &str) -> &'a str {
    &args[args.iter().position(|a| a == flag).expect(flag) + 1]
}

fn without_cache_dir_calls(calls: Vec<Call>) -> Vec<Call> {
    calls
        .into_iter()
        .filter(|c| c.args[..2] != ["cache", "dir"])
        .collect()
}

// --- TestUvRunner ---

#[test]
fn cache_dir_is_asked_from_the_project_directory() {
    let mut uv = FakeUv::new(&[]);
    uv.cache_dir = Some("/project/.uv-cache".into());
    let r = UvRunner { uv: &uv };
    assert_eq!(
        r.cache_dir(Some(Path::new("/project"))).as_deref(),
        Some("/project/.uv-cache")
    );
    assert_eq!(uv.calls()[0].cwd.as_deref(), Some(Path::new("/project")));
    uv.cache_dir = None;
    let r = UvRunner { uv: &uv };
    assert_eq!(r.cache_dir(None), None);
}

#[test]
fn uv_version_is_the_second_word() {
    let uv = FakeUv::new(&[]).version(Some("0.6.16"));
    assert_eq!(UvRunner { uv: &uv }.uv_version().as_deref(), Some("0.6.16"));
    let uv = FakeUv::new(&[]).version(None);
    assert_eq!(UvRunner { uv: &uv }.uv_version(), None);
}

#[test]
fn install_requirements_args_and_env() {
    let uv = FakeUv::new(&[]);
    UvRunner { uv: &uv }
        .install_requirements(
            Path::new("/path/to/requirements.txt"),
            Path::new("/target"),
            &UvConfig::default(),
            Some("3.9"),
            Some("linux"),
            Some("x86_64"),
            None,
        )
        .unwrap();
    let c = &uv.calls()[0];
    assert_eq!(
        c.args,
        [
            "pip",
            "install",
            "-r",
            "/path/to/requirements.txt",
            "--target",
            "/target",
            "--python-version",
            "3.9",
            "--no-compile-bytecode",
            "--python-platform",
            "x86_64-manylinux_2_17"
        ]
    );
    // uv refuses --no-compile-bytecode when UV_COMPILE_BYTECODE is set.
    assert_eq!(c.env_remove, ["UV_COMPILE_BYTECODE"]);
    assert!(uv.runs.lock().unwrap().is_empty());
}

#[test]
fn install_requirements_targets_lambda_platform() {
    for (v, arch, expected) in [
        ("3.11", "x86_64", "x86_64-manylinux_2_17"),
        ("3.11", "arm64", "aarch64-manylinux_2_17"),
        ("3.12", "x86_64", "x86_64-manylinux_2_34"),
        ("3.12", "arm64", "aarch64-manylinux_2_34"),
    ] {
        let uv = FakeUv::new(&[]);
        UvRunner { uv: &uv }
            .install_requirements(
                Path::new("requirements.txt"),
                Path::new("artifacts"),
                &UvConfig::default(),
                Some(v),
                Some("linux"),
                Some(arch),
                None,
            )
            .unwrap();
        assert_eq!(
            arg_after(&uv.calls()[0].args, "--python-platform"),
            expected
        );
    }
    // relative paths are made absolute: uv runs from the project or workspace directory
    let uv = FakeUv::new(&[]);
    UvRunner { uv: &uv }
        .install_requirements(
            Path::new("app/requirements.txt"),
            Path::new(".aws-sam/deps/abc-123"),
            &UvConfig::default(),
            None,
            None,
            None,
            Some(Path::new("/workspace")),
        )
        .unwrap();
    let args = &uv.calls()[0].args;
    assert_eq!(
        arg_after(args, "-r"),
        abspath(Path::new("app/requirements.txt"))
            .display()
            .to_string()
    );
    assert!(Path::new(arg_after(args, "--target")).is_absolute());
    assert!(!args.contains(&"--cache-dir".to_string()));
    assert!(!args.contains(&"--python-platform".to_string()));
}

#[test]
fn install_requirements_compiles_unchecked_hash_bytecode_when_enabled() {
    let uv = FakeUv::new(&[(0, "/usr/bin/python3.13\n", ""), (0, "success", "")]);
    let config = UvConfig {
        compile_bytecode: true,
        ..Default::default()
    };
    UvRunner { uv: &uv }
        .install_requirements(
            Path::new("/r.txt"),
            Path::new("/target"),
            &config,
            Some("3.13"),
            None,
            None,
            None,
        )
        .unwrap();
    let calls = uv.calls();
    assert_eq!(
        calls[0].args,
        [
            "python",
            "find",
            "--no-project",
            "--no-python-downloads",
            "3.13"
        ]
    );
    assert_eq!(arg_after(&calls[1].args, "--python"), "/usr/bin/python3.13");
    assert!(calls[1].args.contains(&"--no-compile-bytecode".to_string()));
    assert!(!calls[1].args.contains(&"--compile-bytecode".to_string()));
    assert_eq!(
        uv.runs.lock().unwrap()[0],
        [
            "/usr/bin/python3.13",
            "-m",
            "compileall",
            "-f",
            "-q",
            "--invalidation-mode",
            "unchecked-hash",
            "/target"
        ]
    );
}

#[test]
fn install_requirements_skips_bytecode_without_a_target_python() {
    let config = UvConfig {
        compile_bytecode: true,
        ..Default::default()
    };
    // python find fails
    let uv = FakeUv::new(&[(2, "", "not found"), (0, "", "")]);
    UvRunner { uv: &uv }
        .install_requirements(
            Path::new("/r"),
            Path::new("/t"),
            &config,
            Some("3.9"),
            None,
            None,
            None,
        )
        .unwrap();
    assert!(!uv.calls()[1].args.contains(&"--python".to_string()));
    assert!(uv.runs.lock().unwrap().is_empty());
    // no target version: no lookup at all
    let uv = FakeUv::new(&[]);
    UvRunner { uv: &uv }
        .install_requirements(
            Path::new("/r"),
            Path::new("/t"),
            &config,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(uv.commands(), ["pip"]);
    // a failing compileall keeps the build
    let mut uv = FakeUv::new(&[(0, "/py\n", "")]);
    uv.run_result = (1, String::new(), "compile error".into());
    UvRunner { uv: &uv }
        .install_requirements(
            Path::new("/r"),
            Path::new("/t"),
            &config,
            Some("3.13"),
            None,
            None,
            None,
        )
        .unwrap();
}

#[test]
fn install_requirements_failure_and_cache_dir() {
    let uv = FakeUv::new(&[(1, "", "error message\n")]);
    assert_eq!(
        UvRunner { uv: &uv }
            .install_requirements(
                Path::new("/r"),
                Path::new("/t"),
                &UvConfig::default(),
                None,
                None,
                None,
                None
            )
            .unwrap_err()
            .to_string(),
        "Failed to install dependencies using uv: UV pip install failed: error message\n"
    );
    let uv = FakeUv::new(&[]);
    let config = UvConfig {
        cache_dir: Some("/custom/cache".into()),
        ..Default::default()
    };
    UvRunner { uv: &uv }
        .install_requirements(
            Path::new("/r"),
            Path::new("/t"),
            &config,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        arg_after(&uv.calls()[0].args, "--cache-dir"),
        "/custom/cache"
    );
}

// --- TestPythonUvDependencyBuilder ---

#[test]
fn extract_python_version() {
    let uv = FakeUv::new(&[]);
    let mut b = builder(&uv);
    for (rt, v) in [
        ("python3.9", "3.9"),
        ("python3.11", "3.11"),
        ("3.10", "3.10"),
    ] {
        b.runtime = Some(rt.into());
        assert_eq!(b.extract_python_version().unwrap(), v);
    }
    for rt in [None, Some(String::new())] {
        b.runtime = rt;
        assert_eq!(
            b.extract_python_version().unwrap_err().to_string(),
            "UV package build failed: Runtime is required but was not provided"
        );
    }
}

#[test]
fn build_from_lock_file_exports_from_project_and_installs_from_workspace() {
    let uv = FakeUv::new(&[]);
    let config = UvConfig {
        groups: vec!["lambda".into()],
        extras: vec!["fast".into()],
        ..Default::default()
    };
    builder(&uv)
        .build_from_lock_file(
            Path::new("/workspace/app/uv.lock"),
            Path::new("/target"),
            Path::new("scratch"),
            "3.9",
            "x86_64",
            &config,
            Path::new("/workspace/app"),
            Path::new("/workspace"),
        )
        .unwrap();
    let export = uv.call("export");
    let req = abspath(Path::new("scratch/lock_requirements.txt"))
        .display()
        .to_string();
    assert_eq!(
        export.args,
        [
            "export",
            "--locked",
            "--format",
            "requirements.txt",
            "--no-emit-project",
            "--no-default-groups",
            "--no-editable",
            "--output-file",
            &req,
            "--python",
            "3.9",
            "--group",
            "lambda",
            "--extra",
            "fast"
        ]
    );
    assert_eq!(export.cwd.as_deref(), Some(Path::new("/workspace/app")));
    let pip = uv.call("pip");
    assert_eq!(arg_after(&pip.args, "-r"), req);
    assert_eq!(pip.cwd.as_deref(), Some(Path::new("/workspace")));
}

#[test]
fn build_from_lock_file_prunes_and_rejects_unlocked_names() {
    let t = tempfile::tempdir().unwrap();
    let lock = t.path().join("uv.lock");
    fs::write(
        &lock,
        "version = 1\n[[package]]\nname = \"boto3\"\n[[package]]\nname = \"python-dateutil\"\n",
    )
    .unwrap();
    let uv = FakeUv::new(&[]);
    let prune = |p: &[&str]| UvConfig {
        prune: p.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    };
    let build = |uv: &FakeUv, config: &UvConfig| {
        builder(uv).build_from_lock_file(
            &lock,
            Path::new("/target"),
            Path::new("/scratch"),
            "3.9",
            "x86_64",
            config,
            t.path(),
            t.path(),
        )
    };
    build(&uv, &prune(&["Boto3", "python_dateutil"])).unwrap();
    let args = uv.call("export").args;
    let pruned: Vec<&String> = args
        .iter()
        .enumerate()
        .filter(|(i, a)| *i > 0 && args[i - 1] == "--prune" && !a.is_empty())
        .map(|(_, a)| a)
        .collect();
    assert_eq!(pruned, ["Boto3", "python_dateutil"]);

    let uv = FakeUv::new(&[]);
    let err = build(&uv, &prune(&["boto3", "botocor"]))
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        format!(
            "Lock file operation failed: Build option uv_prune names packages not in {}: botocor",
            lock.display()
        )
    );
    assert!(uv.calls().is_empty());
}

#[test]
fn lock_export_options_replay_the_recorded_resolver_settings() {
    let t = tempfile::tempdir().unwrap();
    let lock = t.path().join("uv.lock");
    let check = |content: &str, expected: &[&str]| {
        fs::write(&lock, content).unwrap();
        assert_eq!(
            PythonUvDependencyBuilder::lock_export_options(&lock).unwrap(),
            expected,
            "{content}"
        );
    };
    check(
        "[options]\nresolution-mode=\"lowest-direct\"\nprerelease-mode=\"allow\"\nfork-strategy=\"fewest\"\nexclude-newer=\"2024-01-01T00:00:00Z\"\n",
        &[
            "--resolution",
            "lowest-direct",
            "--prerelease",
            "allow",
            "--fork-strategy",
            "fewest",
            "--exclude-newer",
            "2024-01-01T00:00:00Z",
        ],
    );
    check(
        "[options]\nexclude-newer=\"0001-01-01T00:00:00Z\"\nexclude-newer-span=\"P30D\"\n",
        &["--exclude-newer", "P30D"],
    );
    check(
        "[options.exclude-newer-package]\nsix=\"2023-01-02T00:00:00Z\"\nidna=\"2022-01-02T00:00:00Z\"\n",
        &[
            "--exclude-newer-package",
            "six=2023-01-02T00:00:00Z",
            "--exclude-newer-package",
            "idna=2022-01-02T00:00:00Z",
        ],
    );
    check(
        "[options.exclude-newer-package]\nsix={timestamp=\"0001-01-01T00:00:00Z\",span=\"P30D\"}\nidna={timestamp=\"2022-01-02T00:00:00Z\"}\n",
        &[
            "--exclude-newer-package",
            "six=P30D",
            "--exclude-newer-package",
            "idna=2022-01-02T00:00:00Z",
        ],
    );
    check(
        "[options.exclude-newer-package]\nsix=false\nidna=\"2022-01-02T00:00:00Z\"\n",
        &[
            "--exclude-newer-package",
            "six=false",
            "--exclude-newer-package",
            "idna=2022-01-02T00:00:00Z",
        ],
    );
    fs::remove_file(&lock).unwrap();
    assert!(PythonUvDependencyBuilder::lock_export_options(&lock)
        .unwrap()
        .is_empty());
}

#[test]
fn build_from_requirements_runs_from_the_manifest_directory() {
    let uv = FakeUv::new(&[]);
    builder(&uv)
        .build_dependencies(
            Path::new("/artifacts"),
            Path::new("/scratch"),
            Path::new("function/requirements.txt"),
            "x86_64",
            &UvConfig::default(),
        )
        .unwrap();
    let req = abspath(Path::new("function/requirements.txt"));
    let pip = uv.call("pip");
    assert_eq!(arg_after(&pip.args, "-r"), req.display().to_string());
    assert_eq!(pip.cwd.as_deref(), req.parent());
}

#[test]
fn uv_lock_is_not_a_manifest() {
    let uv = FakeUv::new(&[]);
    let err = builder(&uv)
        .build_dependencies(
            Path::new("/a"),
            Path::new("/s"),
            Path::new("/path/to/uv.lock"),
            "x86_64",
            &UvConfig::default(),
        )
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "UV package build failed: Unsupported manifest file: uv.lock"
    );
    assert!(without_cache_dir_calls(uv.calls()).is_empty());
}

#[test]
fn pyproject_with_a_workspace_lock_uses_it() {
    let t = tempfile::tempdir().unwrap();
    let ws = t.path();
    let app = ws.join("app");
    fs::create_dir_all(&app).unwrap();
    fs::write(ws.join("uv.lock"), "version = 1\n").unwrap();
    let ws_out = format!("{}\n", ws.display());
    let uv = FakeUv::new(&[(0, &ws_out, ""), (0, "", ""), (0, "", "")]);
    builder(&uv)
        .build_dependencies(
            Path::new("/artifacts"),
            Path::new("/scratch"),
            &app.join("pyproject.toml"),
            "x86_64",
            &UvConfig::default(),
        )
        .unwrap();
    let calls = without_cache_dir_calls(uv.calls());
    let cmds: Vec<&str> = calls.iter().map(|c| c.args[0].as_str()).collect();
    assert_eq!(cmds, ["workspace", "export", "pip"]);
    assert_eq!(calls[0].cwd.as_deref(), Some(app.as_path()));
    assert_eq!(calls[1].cwd.as_deref(), Some(app.as_path()));
    assert_eq!(calls[2].cwd.as_deref(), Some(ws));
}

#[test]
fn pyproject_without_lock_locks_then_exports() {
    let t = tempfile::tempdir().unwrap();
    let out = format!("{}\n", t.path().display());
    let uv = FakeUv::new(&[(0, &out, "")]);
    builder(&uv)
        .build_dependencies(
            Path::new("/artifacts"),
            Path::new("/scratch"),
            &t.path().join("pyproject.toml"),
            "x86_64",
            &UvConfig::default(),
        )
        .unwrap();
    let calls = without_cache_dir_calls(uv.calls());
    let cmds: Vec<&str> = calls.iter().map(|c| c.args[0].as_str()).collect();
    assert_eq!(cmds, ["workspace", "lock", "export", "pip"]);
    assert_eq!(calls[1].args, ["lock", "--no-progress", "--python", "3.9"]);
}

#[test]
fn resolve_workspace_dir_skips_the_probe_for_old_uv() {
    let t = tempfile::tempdir().unwrap();
    for v in ["0.8.17", "0.9.8"] {
        let uv = FakeUv::new(&[]).version(Some(v));
        assert_eq!(
            builder(&uv).resolve_workspace_dir(t.path()).unwrap(),
            t.path()
        );
        assert!(uv.calls().is_empty());
    }
}

#[test]
fn resolve_workspace_dir_probes_supported_or_unknown_versions() {
    for v in [
        Some("0.9.9"),
        Some("0.9.10"),
        Some("0.10.0"),
        Some("1.0.0"),
        None,
        Some(""),
        Some("unknown"),
        Some("0.9.9rc1"),
    ] {
        let uv = FakeUv::new(&[(0, "/workspace\n", "")]).version(v);
        assert_eq!(
            builder(&uv)
                .resolve_workspace_dir(Path::new("/workspace/app"))
                .unwrap(),
            Path::new("/workspace")
        );
        assert_eq!(uv.calls()[0].args, ["workspace", "dir"]);
        assert_eq!(
            uv.calls()[0].cwd.as_deref(),
            Some(Path::new("/workspace/app"))
        );
        let uv = FakeUv::new(&[(1, "", "Permission denied")]).version(v);
        let err = builder(&uv)
            .resolve_workspace_dir(Path::new("/workspace/app"))
            .unwrap_err();
        assert!(err.to_string().contains("Permission denied"), "{err}");
    }
}

#[test]
fn resolve_workspace_dir_falls_back_for_an_unsupported_command() {
    let t = tempfile::tempdir().unwrap();
    for v in [
        Some("0.9.9"),
        Some("0.10.0"),
        None,
        Some("unknown"),
        Some("0.9.8+dev"),
        Some("0.9.0-alpha.1"),
        Some("0.9.9rc1"),
    ] {
        let uv = FakeUv::new(&[(2, "", "error: unrecognized subcommand 'workspace'")]).version(v);
        assert_eq!(
            builder(&uv).resolve_workspace_dir(t.path()).unwrap(),
            t.path()
        );
        assert_eq!(uv.calls().len(), 1);
    }
}

#[test]
fn workspace_resolution_failure_stops_build() {
    let project = Path::new("path/to");
    for (rc, out, err) in [
        (1, "", "Permission denied"),
        (2, "", "Failed to parse pyproject.toml"),
        (1, "", "[Errno 2] No such file or directory: 'uv'"),
        (2, "", "unrecognized subcommand 'other'"),
        (1, "/workspace", "Failed to read workspace"),
        (1, "", ""),
        (0, "", ""),
        (0, "", "unrecognized subcommand 'workspace'"),
        (0, " \n\t", ""),
    ] {
        let uv = FakeUv::new(&[(rc, out, err)]);
        let e = builder(&uv)
            .build_dependencies(
                Path::new("/target"),
                Path::new("/scratch"),
                &project.join("pyproject.toml"),
                "x86_64",
                &UvConfig::default(),
            )
            .unwrap_err()
            .to_string();
        assert!(
            e.starts_with(
                "UV package build failed: Could not determine the UV workspace root for path/to: "
            ),
            "{e}"
        );
        let expected = if err.is_empty() {
            format!("uv workspace dir returned no workspace path (exit code {rc})")
        } else {
            err.to_string()
        };
        assert!(e.ends_with(&expected), "{e}");
        assert_eq!(without_cache_dir_calls(uv.calls()).len(), 1);
    }
}

#[test]
fn build_dependencies_without_workspace_command() {
    let t = tempfile::tempdir().unwrap();
    for has_lock in [true, false] {
        let lock = t.path().join("uv.lock");
        if has_lock {
            fs::write(&lock, "version = 1\n").unwrap();
        } else {
            let _ = fs::remove_file(&lock);
        }
        let uv = FakeUv::new(&[]).version(Some("0.9.8"));
        builder(&uv)
            .build_dependencies(
                Path::new("/artifacts"),
                Path::new("/scratch"),
                &t.path().join("pyproject.toml"),
                "x86_64",
                &UvConfig::default(),
            )
            .unwrap();
        let calls = without_cache_dir_calls(uv.calls());
        let cmds: Vec<&str> = calls.iter().map(|c| c.args[0].as_str()).collect();
        assert_eq!(
            cmds,
            if has_lock {
                vec!["export", "pip"]
            } else {
                vec!["lock", "export", "pip"]
            }
        );
        assert_eq!(calls.last().unwrap().cwd.as_deref(), Some(t.path()));
    }
}

#[test]
fn nested_errors_wrap_like_upstream() {
    let t = tempfile::tempdir().unwrap();
    let out = format!("{}\n", t.path().display());
    let uv = FakeUv::new(&[(0, &out, ""), (0, "", ""), (2, "", "boom\n")]);
    let e = builder(&uv)
        .build_dependencies(
            Path::new("/a"),
            Path::new("/s"),
            &t.path().join("pyproject.toml"),
            "x86_64",
            &UvConfig::default(),
        )
        .unwrap_err();
    assert_eq!(
        e.to_string(),
        "UV package build failed: Failed to build from pyproject.toml: Lock file operation failed: Failed to export lock file: boom\n"
    );
    let uv = FakeUv::new(&[(1, "", "bad\n")]);
    let e = builder(&uv)
        .build_dependencies(
            Path::new("/a"),
            Path::new("/s"),
            Path::new("/r/requirements.txt"),
            "x86_64",
            &UvConfig::default(),
        )
        .unwrap_err();
    assert_eq!(
        e.to_string(),
        "UV package build failed: Failed to build from requirements: Failed to install dependencies using uv: UV pip install failed: bad\n"
    );
}

#[test]
fn cache_fallback_only_when_the_default_cache_is_not_writable() {
    let t = tempfile::tempdir().unwrap();
    let run = |cache: Option<String>, config: UvConfig| {
        let mut uv = FakeUv::new(&[]);
        uv.cache_dir = cache;
        builder(&uv)
            .build_dependencies(
                Path::new("/a"),
                Path::new("scratch"),
                Path::new("/r/requirements.txt"),
                "x86_64",
                &config,
            )
            .unwrap();
        (uv.call("pip").args, uv.calls().len())
    };
    // writable (creatable under a writable parent): no --cache-dir
    let (args, _) = run(
        Some(t.path().join("new/cache").display().to_string()),
        UvConfig::default(),
    );
    assert!(!args.contains(&"--cache-dir".to_string()));
    // uv can't report it: left alone
    let (args, _) = run(None, UvConfig::default());
    assert!(!args.contains(&"--cache-dir".to_string()));
    // not creatable: an absolute cache under scratch
    let file = t.path().join("file");
    fs::write(&file, "").unwrap();
    let (args, _) = run(
        Some(file.join("cache").display().to_string()),
        UvConfig::default(),
    );
    assert_eq!(
        arg_after(&args, "--cache-dir"),
        abspath(Path::new("scratch/uv-cache")).display().to_string()
    );
    // configured: not probed
    let (args, n) = run(
        Some(file.join("cache").display().to_string()),
        UvConfig {
            cache_dir: Some("/mine".into()),
            ..Default::default()
        },
    );
    assert_eq!(arg_after(&args, "--cache-dir"), "/mine");
    assert_eq!(n, 1);
}

#[test]
fn cache_dir_is_passed_to_lock_and_export() {
    let t = tempfile::tempdir().unwrap();
    let out = format!("{}\n", t.path().display());
    let uv = FakeUv::new(&[(0, &out, "")]);
    builder(&uv)
        .build_dependencies(
            Path::new("/a"),
            Path::new("/s"),
            &t.path().join("pyproject.toml"),
            "x86_64",
            &UvConfig {
                cache_dir: Some("/c".into()),
                ..Default::default()
            },
        )
        .unwrap();
    for c in ["lock", "export", "pip"] {
        assert_eq!(arg_after(&uv.call(c).args, "--cache-dir"), "/c");
    }
}

#[test]
fn requirements_file_names() {
    for n in [
        "requirements.txt",
        "requirements-dev.txt",
        "requirements-prod.txt",
        "requirements-a.txt",
    ] {
        assert!(is_requirements_file(n), "{n}");
    }
    for n in [
        "requirements-.txt",
        "requirements",
        "req.txt",
        "requirements.in",
        "pyproject.toml",
        "uv.lock",
    ] {
        assert!(!is_requirements_file(n), "{n}");
    }
}

#[test]
fn can_create_dir_checks_the_nearest_existing_ancestor() {
    let t = tempfile::tempdir().unwrap();
    assert!(can_create_dir(&t.path().join("a/b")));
    let f = t.path().join("f");
    fs::write(&f, "").unwrap();
    assert!(!can_create_dir(&f));
    assert!(!can_create_dir(&f.join("x")));
}

// --- test_utils.py: detect_uv_manifest ---

#[test]
fn detect_uv_manifest_prefers_a_uv_project() {
    let cases: &[(&[(&str, &str)], &str)] = &[
        (
            &[("pyproject.toml", "[project]\nname = 'test'\n")],
            "requirements.txt",
        ),
        (
            &[("pyproject.toml", "[tool.ruff]\nline-length = 120\n")],
            "requirements.txt",
        ),
        (
            &[(
                "pyproject.toml",
                "[project]\nname = 'test'\ndependencies = ['six']\n",
            )],
            "pyproject.toml",
        ),
        (
            &[(
                "pyproject.toml",
                "[project]\nname = 'test'\ndependencies = []\n",
            )],
            "requirements.txt",
        ),
        (
            &[(
                "pyproject.toml",
                "[project]\nname = 'test'\ndynamic = ['dependencies']\n",
            )],
            "requirements.txt",
        ),
        (
            &[
                (
                    "pyproject.toml",
                    "[project]\nname = 'test'\ndependencies = []\n",
                ),
                ("uv.lock", "version = 1\n"),
            ],
            "pyproject.toml",
        ),
        (&[("pyproject.toml", "[project\n")], "requirements.txt"),
    ];
    for (files, expected) in cases {
        let t = tempfile::tempdir().unwrap();
        fs::write(t.path().join("requirements.txt"), "requests==2.28.0\n").unwrap();
        for (n, c) in *files {
            fs::write(t.path().join(n), c).unwrap();
        }
        assert_eq!(
            detect_uv_manifest(t.path()),
            Some(t.path().join(expected)),
            "{files:?}"
        );
    }
    let t = tempfile::tempdir().unwrap();
    assert_eq!(detect_uv_manifest(t.path()), None);
    fs::write(t.path().join("requirements-dev.txt"), "pytest\n").unwrap();
    assert_eq!(detect_uv_manifest(t.path()), None);
    fs::write(t.path().join("requirements-prod.txt"), "x\n").unwrap();
    assert_eq!(
        detect_uv_manifest(t.path()),
        Some(t.path().join("requirements-prod.txt"))
    );
    fs::write(
        t.path().join("pyproject.toml"),
        "[project]\nname = 'test'\n",
    )
    .unwrap();
    assert_eq!(
        detect_uv_manifest(t.path()),
        Some(t.path().join("requirements-prod.txt"))
    );
    fs::remove_file(t.path().join("requirements-prod.txt")).unwrap();
    assert_eq!(
        detect_uv_manifest(t.path()),
        Some(t.path().join("pyproject.toml"))
    );
}

#[test]
fn config_export_args() {
    assert!(UvConfig::default().to_export_args().is_empty());
    let c = UvConfig {
        groups: vec!["lambda".into()],
        extras: vec!["a".into(), "b".into()],
        all_extras: true,
        prune: vec!["boto3".into()],
        ..Default::default()
    };
    assert_eq!(
        c.to_export_args(),
        [
            "--group",
            "lambda",
            "--extra",
            "a",
            "--extra",
            "b",
            "--all-extras",
            "--prune",
            "boto3"
        ]
    );
}
