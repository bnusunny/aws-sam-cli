//! Ports of `tests/unit/workflows/python_uv/test_workflow.py`.

use std::fs;
use std::sync::Mutex;

use serde_json::json;

use super::*;

/// UV_COMPILE_BYTECODE is process-wide: every test that builds a workflow holds this lock.
static ENV: Mutex<()> = Mutex::new(());

struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let f = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        f.write_pyproject(
            "[build-system]\nrequires = [\"uv_build\"]\nbuild-backend = \"uv_build\"\n",
        );
        f
    }
    fn src(&self) -> &Path {
        self.dir.path()
    }
    fn pyproject(&self) -> PathBuf {
        self.src().join("pyproject.toml")
    }
    fn write_pyproject(&self, extra: &str) {
        fs::write(
            self.pyproject(),
            format!("[project]\nname = \"app\"\nversion = \"0.1.0\"\n{extra}"),
        )
        .unwrap();
    }
    fn requirements(&self) -> PathBuf {
        let r = self.src().join("requirements.txt");
        fs::write(&r, "").unwrap();
        r
    }
    fn params(&self, options: Option<Value>, manifest: Option<PathBuf>) -> BuildParams {
        let mut p = BuildParams::new(
            self.src(),
            "artifacts",
            "scratch_dir",
            manifest.unwrap_or_else(|| self.pyproject()),
        );
        p.runtime = Some("python3.12".into());
        p.options = options.and_then(|o| o.as_object().cloned());
        p
    }
    fn workflow(
        &self,
        options: Option<Value>,
        manifest: Option<PathBuf>,
    ) -> Result<PythonUvWorkflow, LambdaBuilderError> {
        PythonUvWorkflow::new(self.params(options, manifest))
    }
}

fn names(wf: &PythonUvWorkflow) -> Vec<&'static str> {
    wf.actions().iter().map(|a| a.name()).collect()
}

fn with_env<T>(value: Option<&str>, f: impl FnOnce() -> T) -> T {
    let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let old = std::env::var("UV_COMPILE_BYTECODE").ok();
    match value {
        Some(v) => std::env::set_var("UV_COMPILE_BYTECODE", v),
        None => std::env::remove_var("UV_COMPILE_BYTECODE"),
    }
    let out = f();
    match old {
        Some(v) => std::env::set_var("UV_COMPILE_BYTECODE", v),
        None => std::env::remove_var("UV_COMPILE_BYTECODE"),
    }
    out
}

#[test]
fn action_lists_match_upstream() {
    with_env(None, || {
        let f = Fixture::new();
        let wf = f.workflow(None, None).unwrap();
        assert_eq!(names(&wf), ["ResolveDependencies", "CopySource"]);
        assert!(wf.binaries().is_empty());

        let mut p = f.params(None, None);
        p.dependencies_dir = Some("deps".into());
        let wf = PythonUvWorkflow::new(p.clone()).unwrap();
        assert_eq!(
            names(&wf),
            [
                "CleanUp",
                "ResolveDependencies",
                "CopyDependencies",
                "CopySource"
            ]
        );
        p.combine_dependencies = false;
        assert_eq!(
            names(&PythonUvWorkflow::new(p.clone()).unwrap()),
            ["CleanUp", "ResolveDependencies", "CopySource"]
        );
        p.download_dependencies = false;
        p.combine_dependencies = true;
        assert_eq!(
            names(&PythonUvWorkflow::new(p).unwrap()),
            ["CopyDependencies", "CopySource"]
        );

        // no manifest anywhere: copy only
        fs::remove_file(f.pyproject()).unwrap();
        let wf = f.workflow(None, Some(f.src().join("missing.txt"))).unwrap();
        assert_eq!(names(&wf), ["CopySource"]);
        // a missing manifest path is replaced by the detected one
        let r = f.requirements();
        let wf = f.workflow(None, Some(f.src().join("missing.txt"))).unwrap();
        assert_eq!(names(&wf), ["ResolveDependencies", "CopySource"]);
        assert_eq!(
            format!("{:?}", wf.actions()[0])
                .split(" -> ")
                .next()
                .unwrap(),
            format!("ResolveDependencies({}", r.display())
        );
    });
}

#[test]
fn options_are_passed_to_the_build_action() {
    with_env(None, || {
        let f = Fixture::new();
        for (extras_options, extras, all_extras) in [
            (
                json!({"uv_extras": ["fast"]}),
                vec!["fast".to_string()],
                false,
            ),
            (json!({"uv_all_extras": true}), vec![], true),
        ] {
            let mut o =
                json!({"build_logical_id": "Fn", "uv_groups": ["lambda"], "uv_prune": ["boto3"]});
            for (k, v) in extras_options.as_object().unwrap() {
                o[k] = v.clone();
            }
            let c = f.workflow(Some(o), None).unwrap().config;
            assert_eq!(c.groups, ["lambda"]);
            assert_eq!(c.extras, extras);
            assert_eq!(c.all_extras, all_extras);
            assert_eq!(c.prune, ["boto3"]);
            assert!(!c.compile_bytecode);
        }
        assert!(
            f.workflow(Some(json!({"uv_compile_bytecode": true})), None)
                .unwrap()
                .config
                .compile_bytecode
        );
        let r = f.requirements();
        assert!(
            f.workflow(Some(json!({"uv_compile_bytecode": true})), Some(r.clone()))
                .unwrap()
                .config
                .compile_bytecode
        );
        // default-valued export options are allowed on a requirements build
        let wf = f
            .workflow(
                Some(json!({"uv_groups": [], "uv_all_extras": false})),
                Some(r),
            )
            .unwrap();
        assert_eq!(names(&wf)[0], "ResolveDependencies");
        assert!(f
            .workflow(None, None)
            .unwrap()
            .config
            .to_export_args()
            .is_empty());
    });
}

#[test]
fn invalid_options_fail() {
    with_env(None, || {
        let f = Fixture::new();
        for (options, message) in [
            (json!({"uv_groups": "lambda"}), "Build option uv_groups must be a list of non-empty strings, got 'lambda'"),
            (json!({"uv_extras": ["ok", 1]}), "Build option uv_extras must be a list of non-empty strings, got ['ok', 1]"),
            (json!({"uv_groups": [""]}), "uv_groups must be a list of non-empty strings"),
            (json!({"uv_all_extras": "true"}), "uv_all_extras must be true or false"),
            (json!({"uv_prune": "boto3"}), "uv_prune must be a list of non-empty strings"),
            (json!({"uv_prune": [""]}), "uv_prune must be a list of non-empty strings"),
            (json!({"uv_compile_bytecode": "true"}), "uv_compile_bytecode must be true or false"),
            (json!({"uv_compile_bytecode": 1}), "Build option uv_compile_bytecode must be true or false, got 1"),
            (
                json!({"uv_group": ["lambda"], "uv_a": 1}),
                "Unknown uv build option(s): uv_a, uv_group. Supported: uv_groups, uv_extras, uv_all_extras, uv_prune, uv_compile_bytecode",
            ),
            (json!({"uv_extras": ["x"], "uv_all_extras": true}), "uv_extras and uv_all_extras cannot be used together"),
        ] {
            let e = f.workflow(Some(options), None).err().unwrap().to_string();
            assert!(e.starts_with("PythonUvBuilder:Validation - "), "{e}");
            assert!(e.contains(message), "{e} / {message}");
        }
        let r = f.requirements();
        let e = f
            .workflow(
                Some(json!({"uv_groups": ["lambda"], "uv_compile_bytecode": true})),
                Some(r.clone()),
            )
            .err()
            .unwrap()
            .to_string();
        assert!(e.contains("Build options uv_groups need a pyproject.toml project, but this build uses requirements.txt"), "{e}");
        let e = f
            .workflow(
                Some(json!({"uv_prune": ["boto3"], "uv_groups": ["g"]})),
                Some(r),
            )
            .err()
            .unwrap()
            .to_string();
        assert!(
            e.contains("Build options uv_groups, uv_prune need a pyproject.toml project"),
            "{e}"
        );
    });
}

#[test]
fn prune_of_the_project_itself_fails() {
    with_env(None, || {
        let f = Fixture::new();
        for (project, prune) in [
            ("app", "app"),
            ("app", "App"),
            ("my-app", "my_app"),
            ("My_App", "my.app"),
            ("my-app", "My--App"),
        ] {
            fs::write(
                f.pyproject(),
                format!("[project]\nname = \"{project}\"\nversion = \"0.1.0\"\n"),
            )
            .unwrap();
            let e = f
                .workflow(Some(json!({"uv_prune": ["boto3", prune]})), None)
                .err()
                .unwrap()
                .to_string();
            assert_eq!(
                e,
                format!("PythonUvBuilder:Validation - Build option uv_prune cannot name the project being built ({project})")
            );
        }
        f.write_pyproject("");
        assert_eq!(
            f.workflow(Some(json!({"uv_prune": ["app-core"]})), None)
                .unwrap()
                .config
                .prune,
            ["app-core"]
        );
        for content in [
            "[tool.uv.workspace]\nmembers = []\n",
            "[project\n",
            "[project]\nversion = 1\n",
        ] {
            fs::write(f.pyproject(), content).unwrap();
            assert_eq!(
                f.workflow(Some(json!({"uv_prune": ["app"]})), None)
                    .unwrap()
                    .config
                    .prune,
                ["app"]
            );
        }
    });
}

#[test]
fn compile_bytecode_follows_the_environment_unless_set() {
    let f = Fixture::new();
    for v in ["1", "true", "YES", "On", "y", "t"] {
        let c = with_env(Some(v), || f.workflow(None, None).unwrap().config);
        assert!(c.compile_bytecode, "{v}");
    }
    for v in ["0", "false", "OFF", "no", "n", "f", "2", "maybe", ""] {
        let c = with_env(Some(v), || f.workflow(None, None).unwrap().config);
        assert!(!c.compile_bytecode, "{v}");
    }
    let c = with_env(Some("1"), || {
        f.workflow(Some(json!({"uv_compile_bytecode": false})), None)
            .unwrap()
            .config
    });
    assert!(!c.compile_bytecode);
    let r = f.requirements();
    let c = with_env(Some("1"), || {
        f.workflow(Some(json!({"build_logical_id": "Fn"})), Some(r))
            .unwrap()
            .config
    });
    assert!(c.compile_bytecode);
    // without any manifest the build copies only
    fs::remove_file(f.src().join("requirements.txt")).unwrap();
    fs::remove_file(f.pyproject()).unwrap();
    let wf = with_env(Some("1"), || {
        f.workflow(None, Some(f.src().join("missing.txt"))).unwrap()
    });
    assert_eq!(names(&wf), ["CopySource"]);
}
