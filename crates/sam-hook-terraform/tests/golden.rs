//! Golden tests: each `tests/fixtures/<case>` holds a plan, the project directories it
//! needs, and the files (or error) upstream `hook.prepare` produced for it (see
//! `gen_fixtures.py`). Outputs must match byte for byte.

use std::path::{Path, PathBuf};

use sam_hook_terraform::{prepare_with, PrepareParams};

const SKIPPED: [&str; 3] = [
    "copy_terraform_built_artifacts.py",
    "zip.py",
    "z_samcli_backend_override",
];

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn run_case(case: &Path) -> Result<(), String> {
    let dirs: Vec<String> =
        serde_json::from_str(&std::fs::read_to_string(case.join("dirs.json")).unwrap()).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_str().unwrap().to_string();
    for d in &dirs {
        std::fs::create_dir_all(tmp.path().join(d)).unwrap();
    }
    let out = tmp.path().join(".aws-sam-iacs/iacs_metadata");
    let mut params = PrepareParams {
        iac_project_path: tmp.path().to_path_buf(),
        output_dir_path: out.clone(),
        debug: false,
        profile: None,
        region: None,
        skip_prepare_infra: false,
        plan_file: Some(case.join("plan.json")),
        project_root_dir: None,
        mount_symlinks: false,
    };
    if let Ok(text) = std::fs::read_to_string(case.join("params.json")) {
        let extra: serde_json::Value = serde_json::from_str(&text).unwrap();
        if let Some(v) = extra.get("MountSymlinks") {
            params.mount_symlinks = v.as_bool().unwrap();
        }
        if let Some(v) = extra.get("ProjectRootDir").and_then(|v| v.as_str()) {
            params.project_root_dir = Some(PathBuf::from(v.replace("<ROOT>", &root)));
        }
    }
    let expected_dir = case.join("expected");
    let result = prepare_with(&params, Some("python3"));
    let expected_error = std::fs::read_to_string(expected_dir.join("error.txt")).ok();
    match (result, expected_error) {
        (Err(e), Some(expected)) => {
            let got = format!(
                "{}\n{}",
                e.class_name(),
                e.to_string().replace(&root, "<ROOT>")
            );
            if got != expected {
                return Err(format!("error mismatch\n got: {got}\nwant: {expected}"));
            }
            Ok(())
        }
        (Err(e), None) => Err(format!("unexpected error: {e}")),
        (Ok(_), Some(expected)) => Err(format!("expected error {expected}")),
        (Ok(path), None) => {
            if path != out.join("template.json") {
                return Err(format!("metadata path {}", path.display()));
            }
            let mut got: Vec<String> = std::fs::read_dir(&out)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| !SKIPPED.contains(&n.as_str()))
                .collect();
            got.sort();
            let mut want: Vec<String> = std::fs::read_dir(&expected_dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            want.sort();
            if got != want {
                return Err(format!("files {got:?} != {want:?}"));
            }
            for name in want {
                let g = std::fs::read_to_string(out.join(&name))
                    .unwrap()
                    .replace(&root, "<ROOT>");
                let w = std::fs::read_to_string(expected_dir.join(&name)).unwrap();
                if g != w {
                    return Err(format!("{name} differs\n got: {g}\nwant: {w}"));
                }
            }
            let has_makefile = out.join("Makefile").exists();
            for f in SKIPPED {
                if out.join(f).exists() != has_makefile {
                    return Err(format!("{f} presence mismatch"));
                }
            }
            Ok(())
        }
    }
}

#[test]
fn golden_fixtures_match_upstream() {
    let mut cases: Vec<PathBuf> = std::fs::read_dir(fixtures())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .collect();
    cases.sort();
    assert!(cases.len() >= 10, "fixtures missing");
    let failures: Vec<String> = cases
        .iter()
        .filter_map(|c| {
            run_case(c)
                .err()
                .map(|e| format!("{}: {e}", c.file_name().unwrap().to_string_lossy()))
        })
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
