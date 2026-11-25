//! Ports of `tests/unit/workflows/nodejs_npm_esbuild/{test_esbuild,test_actions,test_workflow}.py`.

use std::fs;

use serde_json::json;

use super::*;

fn map(v: Value) -> Map<String, Value> {
    v.as_object().cloned().expect("object")
}

fn touch(dir: &Path, names: &[&str]) {
    for n in names {
        fs::write(dir.join(n), "").unwrap();
    }
}

#[test]
fn builds_entry_points_with_implicit_extensions() {
    let t = tempfile::tempdir().unwrap();
    touch(
        t.path(),
        &["x.js", "y.ts", "implicit.js", "both.ts", "both.js"],
    );
    let cfg = map(json!({"entry_points": ["x.js", "y.ts", "implicit", "both"]}));
    let mut b = EsbuildCommandBuilder::new(t.path(), Path::new("artifacts"), &cfg, Path::new(""));
    b.build_entry_points().unwrap();
    assert_eq!(b.command, ["x.js", "y.ts", "implicit.js", "both.ts"]);

    let cfg = map(json!({"entry_points": ["missing"]}));
    let mut b = EsbuildCommandBuilder::new(t.path(), Path::new("a"), &cfg, Path::new(""));
    assert_eq!(
        b.build_entry_points().err().unwrap().to_string(),
        format!("entry point {}/missing does not exist", t.path().display())
    );
}

#[test]
fn entry_point_errors_match_upstream() {
    let p = Path::new("s");
    let check = |cfg: Value, msg: &str| {
        let cfg = map(cfg);
        let mut b = EsbuildCommandBuilder::new(p, p, &cfg, p);
        assert_eq!(b.build_entry_points().err().unwrap().to_string(), msg);
    };
    check(
        json!({"minify": true}),
        "entry_points not set ({'minify': True})",
    );
    check(
        json!({"entry_points": "a.js"}),
        "entry_points must be a list ({'entry_points': 'a.js'})",
    );
    check(
        json!({"entry_points": []}),
        "entry_points must not be empty ({'entry_points': []})",
    );
}

#[test]
fn builds_default_values() {
    let cfg = Map::new();
    let p = Path::new("scratch");
    let mut b = EsbuildCommandBuilder::new(p, Path::new("artifacts"), &cfg, p);
    b.build_default_values();
    assert_eq!(
        b.command,
        [
            "--bundle",
            "--platform=node",
            "--outdir=artifacts",
            "--target=es2020",
            "--format=cjs",
            "--minify"
        ]
    );
}

#[test]
fn builds_args_from_config() {
    let cfg = map(json!({
        "minify": true,
        "sourcemap": false,
        "sources_content": "false",
        "format": "esm",
        "target": "node20",
        "loader": [".proto=text", ".json=js"],
        "external": ["aws-sdk", "axios"],
        "out_extension": [".js=.mjs"],
        "main_fields": "module,main",
        "bundle": false,
        "use_npm_ci": true,
        "entry_points": ["x"],
    }));
    let p = Path::new("s");
    let mut b = EsbuildCommandBuilder::new(p, p, &cfg, p);
    b.build_esbuild_args_from_config().unwrap();
    assert_eq!(
        b.command,
        [
            "--minify",
            "--sources-content=false",
            "--format=esm",
            "--target=node20",
            "--loader:.proto=text",
            "--loader:.json=js",
            "--external:aws-sdk",
            "--external:axios",
            "--out-extension:.js=.mjs",
            "--main-fields=module,main",
        ]
    );
    let cfg = map(json!({"x": 5}));
    let mut b = EsbuildCommandBuilder::new(p, p, &cfg, p);
    assert_eq!(
        b.build_esbuild_args_from_config()
            .err()
            .unwrap()
            .to_string(),
        "('Failed to determine the type of the configuration: %s', 5)"
    );
}

#[test]
fn combined_builder_exclude_all_dependencies() {
    let t = tempfile::tempdir().unwrap();
    touch(t.path(), &["x.js"]);
    let manifest = t.path().join("package.json");
    fs::write(
        &manifest,
        r#"{"dependencies": {"@faker-js/faker": "7.1.0", "uuidv4": "^6.2.12", "axios": "0.0.0"}}"#,
    )
    .unwrap();
    let cfg = map(json!({"entry_points": ["x.js"], "loader": [".proto=text", ".json=js"]}));
    let mut b = EsbuildCommandBuilder::new(t.path(), Path::new("artifacts"), &cfg, &manifest);
    b.build_entry_points()
        .unwrap()
        .build_default_values()
        .build_esbuild_args_from_config()
        .unwrap()
        .build_with_no_dependencies()
        .unwrap();
    assert_eq!(
        b.command,
        [
            "x.js",
            "--bundle",
            "--platform=node",
            "--outdir=artifacts",
            "--target=es2020",
            "--format=cjs",
            "--minify",
            "--loader:.proto=text",
            "--loader:.json=js",
            "--external:@faker-js/faker",
            "--external:uuidv4",
            "--external:axios",
        ]
    );
}

#[test]
fn suffix_follows_pathlib() {
    assert!(has_suffix("a.js"));
    assert!(has_suffix("dir.x/a.ts"));
    assert!(!has_suffix("a"));
    assert!(!has_suffix(".hidden"));
    assert!(!has_suffix("a."));
    assert!(!has_suffix("dir.x/a"));
}

#[test]
fn version_tuples_compare_like_python() {
    assert!(version_tuple("0.14.2").unwrap() < version_tuple("0.14.13").unwrap());
    assert!(version_tuple("0.28.2").unwrap() > version_tuple("0.14.13").unwrap());
    assert_eq!(
        version_tuple("0.x").unwrap_err(),
        "invalid literal for int() with base 10: 'x'"
    );
}

#[cfg(unix)]
fn fake_esbuild(dir: &Path, script: &str) -> Arc<SubprocessEsbuild> {
    use std::os::unix::fs::PermissionsExt;
    let exe = dir.join("esbuild");
    fs::write(&exe, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    Arc::new(SubprocessEsbuild {
        executable_search_paths: vec![dir.to_path_buf()],
    })
}

// test_actions.py: skip_deps / `./node_modules/*` checks the version, marks the manifest's
// dependencies external and drops the `external` option.
#[cfg(unix)]
#[test]
fn bundle_action_with_external_node_modules() {
    let t = tempfile::tempdir().unwrap();
    touch(t.path(), &["x.js"]);
    let manifest = t.path().join("package.json");
    fs::write(&manifest, r#"{"dependencies": {"a": "1", "b": "2"}}"#).unwrap();
    let action =
        |esbuild: Arc<SubprocessEsbuild>, cfg: Value, skip_deps: bool| EsbuildBundleAction {
            working_directory: t.path().to_path_buf(),
            output_directory: "out".into(),
            bundler_config: map(cfg),
            esbuild,
            manifest: manifest.clone(),
            skip_deps,
        };
    let new = fake_esbuild(t.path(), "echo 0.14.13");
    let a = action(
        new.clone(),
        json!({"entry_points": ["x.js"], "external": ["./node_modules/*"]}),
        false,
    );
    assert_eq!(
        a.command().unwrap(),
        [
            "--external:a",
            "--external:b",
            "x.js",
            "--bundle",
            "--platform=node",
            "--outdir=out",
            "--target=es2020",
            "--format=cjs",
            "--minify"
        ]
    );
    let a = action(new, json!({"entry_points": ["x.js"]}), true);
    assert_eq!(a.command().unwrap()[..2], ["--external:a", "--external:b"]);

    let old = fake_esbuild(t.path(), "echo 0.14.12");
    let a = action(old, json!({"entry_points": ["x.js"]}), true);
    assert_eq!(
        a.command().unwrap_err().to_string(),
        "Unsupported esbuild version. To use a dependency layer, the esbuild version must be at least 0.14.13. Version found: 0.14.12"
    );
    let failing = fake_esbuild(t.path(), "echo boom >&2; exit 1");
    let a = action(failing.clone(), json!({"entry_points": ["x.js"]}), false);
    assert_eq!(
        a.execute().unwrap_err(),
        ActionError::Failed("Esbuild Failed: boom".into())
    );
    let a = action(
        failing,
        json!({"entry_points": ["x.js"], "external": 1}),
        false,
    );
    assert_eq!(
        a.execute().unwrap_err(),
        ActionError::Unknown("argument of type 'int' is not iterable".into())
    );
}

#[test]
fn py_repr_matches_python() {
    assert_eq!(
        py_repr(&json!({"a": [1, "b", null, true], "c": {"d": "it's"}})),
        r#"{'a': [1, 'b', None, True], 'c': {'d': "it's"}}"#
    );
}

// test_workflow.py: action lists. Construction runs `npm root` in the build dir.
fn workflow(f: impl FnOnce(&mut BuildParams)) -> Result<Vec<&'static str>, LambdaBuilderError> {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    let scratch = t.path().join("scratch");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&scratch).unwrap();
    fs::write(src.join("package.json"), "{}").unwrap();
    let mut p = BuildParams::new(
        &src,
        t.path().join("art"),
        &scratch,
        src.join("package.json"),
    );
    p.runtime = Some("nodejs24.x".into());
    f(&mut p);
    let wf = NodejsNpmEsbuildWorkflow::new(p)?;
    Ok(wf.actions().iter().map(|a| a.name()).collect())
}

#[test]
fn action_lists_match_upstream() {
    if which("npm", &[]).is_empty() {
        eprintln!("npm not on PATH; skipping");
        return;
    }
    assert_eq!(
        workflow(|_| {}).unwrap(),
        ["CopySource", "NpmInstall", "EsbuildBundle"]
    );
    assert_eq!(
        workflow(|p| p.dependencies_dir = Some(p.scratch_dir.join("../deps"))).unwrap(),
        [
            "CopySource",
            "NpmInstall",
            "EsbuildBundle",
            "CleanUp",
            "MoveDependencies"
        ]
    );
    assert_eq!(
        workflow(|p| {
            p.dependencies_dir = Some(p.scratch_dir.join("../deps"));
            p.download_dependencies = false;
        })
        .unwrap(),
        ["CopySource", "LinkSource", "EsbuildBundle"]
    );
    assert_eq!(
        workflow(|p| p.build_in_source = Some(true)).unwrap(),
        ["NpmUpdate", "EsbuildBundle"]
    );
    assert_eq!(
        workflow(|p| p.manifest_path = p.source_dir.join("missing.json")).unwrap(),
        ["EsbuildBundle"]
    );
    assert_eq!(
        workflow(|p| p.download_dependencies = false).err().unwrap().to_string(),
        "Esbuild Failed: Lambda Builders was unable to find the location of the dependencies since a dependencies directory was not provided and downloading dependencies is disabled."
    );
}
