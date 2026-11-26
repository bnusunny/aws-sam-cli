//! Parity cases for go_modules, rust_cargo and custom_make: upstream's integration tests
//! (`tests/integration/workflows/{go_modules,rust_cargo,custom_make}`) plus the error paths.
//!
//! Host needs: `go` >= 1.11, `cargo` + `cargo-lambda` (+ `zig` for arm64), `make`, `python` with
//! pip (the custom_make Makefiles call it). Option strings may say `<TESTDATA>` for the side's
//! testdata copy.

use std::path::Path;
use std::process::Command;

use serde_json::json;

use super::Case;

const GO_RT: &str = "go1.x";
const RUST_RT: &str = "provided";
const MAKE_RT: &str = "provided";

/// `test_builds_workspace_members_into_shared_target_dir`: member `foo` was built first, the
/// way the builder builds it, so the shared `target/lambda` holds two binaries.
fn prebuild_workspace_foo(root: &Path) {
    let ws = root.join("workspaces");
    let st = Command::new("cargo")
        .args(["lambda", "build", "--release"])
        .current_dir(ws.join("foo"))
        .env("CARGO_TARGET_DIR", ws.join("target"))
        .status()
        .expect("cargo lambda build");
    assert!(st.success(), "prebuilding workspaces/foo failed");
}

pub fn cases() -> Vec<Case> {
    let go = |name: &str, project: &str, handler: Option<&str>| {
        let c = Case::new(
            "GoModulesBuilder",
            name,
            "go_modules/testdata",
            "go",
            "modules",
            GO_RT,
        )
        .src(project, &format!("{project}/go.mod"));
        match handler {
            Some(h) => c.options(json!({"artifact_executable_name": h})),
            None => c,
        }
    };
    let rust = |name: &str, source: &str, manifest: &str| {
        Case::new(
            "RustCargoLambdaBuilder",
            name,
            "rust_cargo/testdata",
            "rust",
            "cargo",
            RUST_RT,
        )
        .src(source, manifest)
    };
    let make = |name: &str, project: &str, options: serde_json::Value| {
        Case::new(
            "CustomMakeBuilder",
            name,
            "custom_make/testdata",
            "provided",
            "",
            MAKE_RT,
        )
        .src(project, &format!("{project}/Makefile"))
        .options(options)
    };
    let fid = json!({"build_logical_id": "HelloWorldFunction"});

    vec![
        // test_go.py
        go("no-deps", "no-deps", Some("no-deps-main")),
        go("with-deps", "with-deps", Some("with-deps-main")),
        go("broken-deps", "broken-deps", Some("failed")),
        go("no-deps+arm64", "no-deps", Some("no-deps-main-arm64")).arch("arm64"),
        go("no-deps+trimpath", "no-deps", None)
            .options(json!({"artifact_executable_name": "no-deps-main", "trim_go_path": true})),
        go("no-deps-copy+trimpath", "no-deps-copy", None).options(
            json!({"artifact_executable_name": "no-deps-main-copy", "trim_go_path": true}),
        ),
        go("no-deps-copy", "no-deps-copy", None).options(
            json!({"artifact_executable_name": "no-deps-main-copy", "trim_go_path": false}),
        ),
        go("nested_build_folder", "x", Some("helloWorld")).src(
            "nested_build_folder/cmd/helloWorld",
            "nested_build_folder/go.mod",
        ),
        go("no-deps+provided", "no-deps", Some("helloWorld")).runtime("provided"),
        // beyond upstream's tests
        go("no-deps+provided+no-handler", "no-deps", None).runtime("provided"),
        go("no-deps+provided.al2023", "no-deps", Some("bootstrap")).runtime("provided.al2023"),
        go("no-deps+debug", "no-deps", Some("main")).mode("debug"),
        go("no-deps+no-handler", "no-deps", None),
        // the retry with <source>/<handler> as the package
        go(
            "nested_build_folder+handler-subdir",
            "nested_build_folder",
            Some("cmd/helloWorld"),
        ),
        go("no-deps+python3.12", "no-deps", Some("main")).runtime("python3.12"),
        // test_rust_cargo.py
        rust("fail", "fail", "fail/Cargo.toml")
            .options(json!({"artifact_executable_name": "fail"})),
        rust("hello", "hello", "hello/Cargo.toml"),
        rust("hello+handler", "hello", "hello/Cargo.toml")
            .options(json!({"artifact_executable_name": "hello"})),
        rust("hello+arm64", "hello", "hello/Cargo.toml")
            .arch("arm64")
            .options(json!({"artifact_executable_name": "hello"})),
        rust("workspaces+handler", "workspaces", "workspaces/Cargo.toml")
            .options(json!({"artifact_executable_name": "foo"})),
        rust("workspaces/bar", "workspaces/bar", "workspaces/Cargo.toml"),
        {
            let mut c = rust(
                "workspaces/bar+shared-target",
                "workspaces/bar",
                "workspaces/bar/Cargo.toml",
            );
            c.setup = Some(prebuild_workspace_foo);
            c
        },
        rust(
            "workspaces+package-flag",
            "workspaces",
            "workspaces/Cargo.toml",
        )
        .options(json!({"cargo_lambda_flags": ["--package", "foo"]})),
        rust(
            "multi-binary+function_a",
            "multi-binary",
            "multi-binary/Cargo.toml",
        )
        .options(json!({"artifact_executable_name": "function_a"})),
        rust(
            "multi-binary+function_b",
            "multi-binary",
            "multi-binary/Cargo.toml",
        )
        .options(json!({"artifact_executable_name": "function_b"})),
        // beyond upstream's tests
        rust(
            "multi-binary+no-handler",
            "multi-binary",
            "multi-binary/Cargo.toml",
        ),
        {
            // A debug build's DWARF string layout follows the root's text: two Python builds
            // at two roots differ in `.debug_info`, at one root they are identical.
            let mut c = rust("hello+debug", "hello", "hello/Cargo.toml").mode("debug");
            c.same_root = true;
            c
        },
        rust("hello+provided.al2023", "hello", "hello/Cargo.toml").runtime("provided.al2023"),
        // test_custom_make.py
        make("makefile-root", "makefile-root", fid.clone()),
        make("makefile-root+in-source", "makefile-root", fid.clone()).in_source(),
        make(
            "makefile-in-different-working-directory",
            "makefile-in-different-working-directory",
            fid.clone(),
        ),
        make(
            "makefile-in-different-working-directory+working_directory",
            "makefile-in-different-working-directory",
            json!({"build_logical_id": "HelloWorldFunction",
                   "working_directory": "<TESTDATA>/makefile-in-different-working-directory/source_code"}),
        ),
        make(
            "makefile-root+unknown-target",
            "makefile-root",
            json!({"build_logical_id": "HelloWorldFunction2"}),
        ),
        // beyond upstream's tests
        make("makefile-root+no-logical-id", "makefile-root", json!({})),
        make(
            "makefile-root+missing-makefile",
            "makefile-root",
            fid.clone(),
        )
        .src("makefile-root", "makefile-root/NoSuchMakefile"),
        make("makefile-root+python3.12-runtime", "makefile-root", fid).runtime("python3.12"),
        // review r4 F7: Popen's OSError names the missing cwd
        make(
            "makefile-root+missing-working-directory",
            "makefile-root",
            json!({"build_logical_id": "HelloWorldFunction",
                   "working_directory": "/nonexist-wd-review-r4"}),
        ),
    ]
}
